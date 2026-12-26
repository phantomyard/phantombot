//! The contract runner (app/PLAN.md R7). A suite is a data file,
//! `tests/contract/<area>.suite.json`, next to its recorded answers,
//! `tests/contract/<area>.expected.json`. Each case runs a real binary against
//! a throwaway home and compares exit code, normalised stdout/stderr and the
//! files left behind. The answers were recorded from the TypeScript engine
//! before it was deleted, so they are what an existing install relies on.
//!
//!   phantomyard-contract --impl app/target/debug/phantomyard-native \
//!       tests/contract/*.suite.json
//!
//! `--alt <binary>` runs every other step on a second binary, on the same
//! state files: use it to check a new build against an older one. `--record`
//! writes the answers of `--impl` into the expected files, for a new case or a
//! deliberate change of behaviour; only cases that differ are rewritten.
//! Without `--record` the runner exits 1 on any mismatch.
//!
//! Suites select a file snapshot with `"files"` and can prepare the case home
//! with declarative `setup` operations. A case can be limited with
//! `engineOnly`, `unixOnly` and `posixOnly`.

mod judge_snapshot;
mod memory_snapshot;
mod mock_embed;
mod tasks_snapshot;
mod vault_snapshot;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// How long one step may run before it is killed and the case fails — the TS
/// runner's `spawnSync(..., timeout: 120_000)`.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// The named workspaces every case gets under `<HOME>/ws` (runner.ts LABELS).
const LABELS: &[&str] = &["a", "b", "c", "rel"];

/// A JSON value that remembers the order its object keys were written in.
/// A log line is parsed and re-emitted for the comparison, and the recorded
/// expectations come from `JSON.stringify`, which keeps insertion order.
/// serde_json's `preserve_order` feature would give the same thing, but
/// features unify across the workspace: enabling it here flips the engine's
/// `serde_json::Map` from BTreeMap to IndexMap and changes its output. The
/// runner keeps its own ordered view instead.
#[derive(Clone)]
enum OJson {
    Object(Vec<(String, OJson)>),
    Array(Vec<OJson>),
    Value(Value),
}

impl<'de> serde::Deserialize<'de> for OJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = OJson;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<OJson, E> {
                Ok(OJson::Value(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<OJson, E> {
                Ok(OJson::Value(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<OJson, E> {
                Ok(OJson::Value(Value::from(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<OJson, E> {
                Ok(OJson::Value(Value::from(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<OJson, E> {
                Ok(OJson::Value(Value::String(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<OJson, E> {
                Ok(OJson::Value(Value::String(v)))
            }
            fn visit_unit<E>(self) -> Result<OJson, E> {
                Ok(OJson::Value(Value::Null))
            }
            fn visit_none<E>(self) -> Result<OJson, E> {
                Ok(OJson::Value(Value::Null))
            }
            fn visit_some<D2>(self, d: D2) -> Result<OJson, D2::Error>
            where
                D2: serde::Deserializer<'de>,
            {
                <OJson as serde::Deserialize>::deserialize(d)
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<OJson, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(v) = seq.next_element::<OJson>()? {
                    out.push(v);
                }
                Ok(OJson::Array(out))
            }
            fn visit_map<A>(self, mut map: A) -> Result<OJson, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out: Vec<(String, OJson)> = Vec::new();
                while let Some(k) = map.next_key::<String>()? {
                    let v = map.next_value::<OJson>()?;
                    // JSON.parse keeps the last value at the first key's place.
                    if let Some(e) = out.iter_mut().find(|(ek, _)| *ek == k) {
                        e.1 = v;
                    } else {
                        out.push((k, v));
                    }
                }
                Ok(OJson::Object(out))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl OJson {
    fn write(&self, out: &mut String) {
        match self {
            OJson::Object(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
            OJson::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            OJson::Value(v) => out.push_str(&json_scalar(v)),
        }
    }

    /// `JSON.stringify(value, null, 2)` plus a newline: the shape the expected
    /// files are kept in, so a recording changes only the cases that changed.
    fn to_pretty_json(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out.push('\n');
        out
    }

    fn write_pretty(&self, out: &mut String, depth: usize) {
        let indent = |out: &mut String, depth: usize| {
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
        };
        match self {
            OJson::Object(entries) if !entries.is_empty() => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    indent(out, depth + 1);
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push_str(": ");
                    v.write_pretty(out, depth + 1);
                }
                indent(out, depth);
                out.push('}');
            }
            OJson::Array(items) if !items.is_empty() => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    indent(out, depth + 1);
                    v.write_pretty(out, depth + 1);
                }
                indent(out, depth);
                out.push(']');
            }
            other => other.write(out),
        }
    }

    /// Replace a key in place, or add it at the end.
    fn set(&mut self, key: &str, value: OJson) {
        if let OJson::Object(entries) = self {
            match entries.iter_mut().find(|(k, _)| k == key) {
                Some(e) => e.1 = value,
                None => entries.push((key.to_string(), value)),
            }
        }
    }

    fn get(&self, key: &str) -> Option<&OJson> {
        match self {
            OJson::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            OJson::Value(Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            OJson::Value(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            OJson::Value(Value::Number(n)) => n.as_u64(),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[OJson]> {
        match self {
            OJson::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&[(String, OJson)]> {
        match self {
            OJson::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn from_str(s: &str) -> OJson {
        OJson::Value(Value::String(s.to_string()))
    }

    fn from_u64(n: u64) -> OJson {
        OJson::Value(Value::from(n))
    }

    fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
}

impl std::fmt::Display for OJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = String::new();
        self.write(&mut s);
        f.write_str(&s)
    }
}

/// The compact form `JSON.stringify` would print for a scalar: a whole float
/// prints without its `.0` (`1.0` -> `1`), which serde_json does not do.
fn json_scalar(v: &Value) -> String {
    if let Value::Number(n) = v {
        if let Some(f) = n.as_f64() {
            if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 && n.to_string().contains('.')
            {
                return format!("{}", f as i64);
            }
        }
    }
    v.to_string()
}

/// Variables a child needs to run at all; nothing phantombot-specific leaks
/// in. Same list as tests/contract/runner.ts PASS_ENV.
const PASS_ENV: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMDRIVE",
    "PSMODULEPATH",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PROGRAMDATA",
    "COMMONPROGRAMFILES",
    "USERNAME",
    "USERDOMAIN",
    "COMPUTERNAME",
    "APPDATA",
    "LOCALAPPDATA",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "NUMBER_OF_PROCESSORS",
    "OS",
];

#[derive(Clone)]
struct Impl {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
}

struct Step {
    // Fixture preparation runs on the primary engine and does not enter the golden.
    prepare: bool,
    setup: Vec<SetupOp>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    stdin: Option<String>,
    color: Option<bool>,
}

/// A declarative setup step: the state a case starts from, written as data
/// (the TypeScript runner's ctx seeder helpers, spelled out).
#[derive(Clone)]
enum SetupOp {
    RemoveFixtureFile {
        path: String,
    },
    MarkFixtureModified {
        path: String,
    },
    ClearIndexVersion {
        persona: String,
    },
    SeedTasks(tasks_snapshot::Fixture),
    SeedIndexedTurn(memory_snapshot::TurnFixture),
    SeedIndexVector(memory_snapshot::VectorFixture),
    SeedDrawer {
        persona: String,
        id: String,
        kind: String,
        content: String,
        status: String,
    },
    SeedVault {
        persona: String,
        identity_file: Option<String>,
        secrets: BTreeMap<String, String>,
    },
    PoisonVaultRow {
        persona: String,
        name: String,
    },
    SeedEnvVault {
        secrets: BTreeMap<String, String>,
    },
    Mkdir {
        dir: String,
    },
    /// `seedTurn(id, state)`: a turn registry record for a live, finished,
    /// crashed or expired turn.
    SeedTurn {
        id: String,
        state: String,
    },
    /// `seedLock(label, fields, agoMs)`: a workspace lock record whose pid is
    /// a process that has already exited.
    SeedLock {
        label: String,
        fields: Vec<(String, OJson)>,
        ago_ms: u64,
    },
    /// `seedTicket(label, owner)`: a guard ticket next to a lock record.
    SeedTicket {
        label: String,
        owner: String,
    },
    /// `write(dir, name, body)`: a raw file under the case home.
    Write {
        dir: String,
        name: String,
        body: String,
    },
    /// `chmod(dir, mode)`: a permission change on a directory under the home.
    Chmod {
        dir: String,
        mode: u32,
    },
}

struct Case {
    mock_embed: bool,
    name: String,
    engine_only: bool,
    unix_only: bool,
    posix_only: bool,
    setup: Vec<SetupOp>,
    steps: Vec<Step>,
}

struct Suite {
    area: String,
    route: String,
    log_prefix: String,
    files: String,
    /// The TypeScript suite's `normText`, for the normalisations that are not
    /// a property of the area's output shape: `"stamp"` folds a backup /
    /// restore stamp (`\d{8}T\d{6}Z`) to `<STAMP>`.
    norm_text: Option<String>,
    cases: Vec<Case>,
}

fn require<'a>(obj: &'a OJson, key: &str, what: &str) -> Result<&'a OJson, String> {
    obj.get(key)
        .ok_or_else(|| format!("{what}: {key} is required"))
}

fn str_of<'a>(obj: &'a OJson, key: &str, what: &str) -> Result<&'a str, String> {
    require(obj, key, what)?
        .as_str()
        .ok_or_else(|| format!("{what}: {key} must be a string"))
}

fn str_map(v: Option<&OJson>, what: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let Some(v) = v else { return Ok(out) };
    let entries = v
        .as_object()
        .ok_or_else(|| format!("{what}: env must be an object"))?;
    for (k, val) in entries {
        out.insert(
            k.clone(),
            val.as_str()
                .ok_or_else(|| format!("{what}: env values must be strings"))?
                .to_string(),
        );
    }
    Ok(out)
}

fn parse_setup(v: Option<&OJson>, area: &str, name: &str) -> Result<Vec<SetupOp>, String> {
    let mut out = Vec::new();
    let Some(v) = v else { return Ok(out) };
    let what = format!("{area}: case \"{name}\": setup");
    let list = v
        .as_array()
        .ok_or_else(|| format!("{what} must be an array"))?;
    for item in list {
        let op = str_of(item, "op", &what)?;
        let parsed = match op {
            "removeFixtureFile" => SetupOp::RemoveFixtureFile {
                path: str_of(item, "path", &what)?.to_string(),
            },
            "markFixtureModified" => SetupOp::MarkFixtureModified {
                path: str_of(item, "path", &what)?.to_string(),
            },
            "clearIndexVersion" => SetupOp::ClearIndexVersion {
                persona: str_of(item, "persona", &what)?.to_string(),
            },
            "seedTasks" => {
                let mut json = String::new();
                item.write(&mut json);
                SetupOp::SeedTasks(
                    serde_json::from_str(&json)
                        .map_err(|error| format!("{what} seedTasks: {error}"))?,
                )
            }
            "seedIndexVector" => {
                let mut json = String::new();
                item.write(&mut json);
                SetupOp::SeedIndexVector(
                    serde_json::from_str(&json)
                        .map_err(|error| format!("{what} seedIndexVector: {error}"))?,
                )
            }
            "seedIndexedTurn" => {
                let mut json = String::new();
                item.write(&mut json);
                SetupOp::SeedIndexedTurn(
                    serde_json::from_str(&json)
                        .map_err(|error| format!("{what} seedIndexedTurn: {error}"))?,
                )
            }
            "seedDrawer" => SetupOp::SeedDrawer {
                persona: str_of(item, "persona", &what)?.to_string(),
                id: str_of(item, "id", &what)?.to_string(),
                kind: str_of(item, "kind", &what)?.to_string(),
                content: str_of(item, "content", &what)?.to_string(),
                status: str_of(item, "status", &what)?.to_string(),
            },
            "seedVault" => SetupOp::SeedVault {
                persona: str_of(item, "persona", &what)?.to_string(),
                identity_file: item
                    .get("identityFile")
                    .map(|_| str_of(item, "identityFile", &what).map(str::to_string))
                    .transpose()?,
                secrets: str_map(item.get("secrets"), &what)?,
            },
            "poisonVaultRow" => SetupOp::PoisonVaultRow {
                persona: str_of(item, "persona", &what)?.to_string(),
                name: str_of(item, "name", &what)?.to_string(),
            },
            "seedEnvVault" => SetupOp::SeedEnvVault {
                secrets: str_map(item.get("secrets"), &what)?,
            },
            "mkdir" => SetupOp::Mkdir {
                dir: str_of(item, "dir", &what)?.to_string(),
            },
            "seedTurn" => SetupOp::SeedTurn {
                id: str_of(item, "id", &what)?.to_string(),
                state: str_of(item, "state", &what)?.to_string(),
            },
            "seedLock" => SetupOp::SeedLock {
                label: str_of(item, "label", &what)?.to_string(),
                fields: match item.get("fields") {
                    None => Vec::new(),
                    Some(f) => f
                        .as_object()
                        .ok_or_else(|| format!("{what}: seedLock fields must be an object"))?
                        .to_vec(),
                },
                ago_ms: item.get("agoMs").and_then(|v| v.as_u64()).unwrap_or(60_000),
            },
            "seedTicket" => SetupOp::SeedTicket {
                label: str_of(item, "label", &what)?.to_string(),
                owner: str_of(item, "owner", &what)?.to_string(),
            },
            "write" => SetupOp::Write {
                dir: str_of(item, "dir", &what)?.to_string(),
                name: str_of(item, "name", &what)?.to_string(),
                body: str_of(item, "body", &what)?.to_string(),
            },
            "chmod" => SetupOp::Chmod {
                dir: str_of(item, "dir", &what)?.to_string(),
                mode: item
                    .get("mode")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| format!("{what}: chmod mode must be a number"))?
                    as u32,
            },
            other => return Err(format!("{what}: unknown op \"{other}\"")),
        };
        out.push(parsed);
    }
    Ok(out)
}

fn parse_suite(text: &str, path: &Path) -> Result<Suite, String> {
    let root: OJson = serde_json::from_str(text).map_err(|e| format!("{path:?}: {e}"))?;
    if root.as_object().is_none() {
        return Err("suite must be an object".to_string());
    }
    let area = str_of(&root, "area", "suite")?.to_string();
    let route = root
        .get("route")
        .and_then(|v| v.as_str())
        .unwrap_or(&area)
        .to_string();
    let log_prefix = str_of(&root, "logPrefix", "suite")?.to_string();
    let files = root
        .get("files")
        .and_then(|v| v.as_str())
        .unwrap_or("snapshot")
        .to_string();
    if !matches!(
        files.as_str(),
        "none"
            | "snapshot"
            | "reply-mode"
            | "judge"
            | "env"
            | "vault"
            | "memory"
            | "memory-writes"
            | "tasks"
    ) {
        return Err(format!(
            "{area}: files \"{files}\" is not supported by the Rust runner"
        ));
    }
    let norm_text = match root.get("normText") {
        None => None,
        Some(v) => {
            let kind = v
                .as_str()
                .ok_or_else(|| "suite: normText must be a string".to_string())?;
            if !matches!(kind, "stamp" | "tasks") {
                return Err(format!(
                    "{area}: normText \"{kind}\" is not supported by the Rust runner"
                ));
            }
            Some(kind.to_string())
        }
    };
    let cases_v = require(&root, "cases", "suite")?
        .as_array()
        .ok_or("suite: cases must be an array")?;
    let mut out = Vec::new();
    for c in cases_v {
        let name = str_of(c, "name", "case")?.to_string();
        if c.get("teardown").is_some() {
            return Err(format!(
                "{area}: case \"{name}\" uses \"teardown\", not in the data format yet"
            ));
        }
        let what = format!("{area}: case \"{name}\"");
        let steps_v = require(c, "steps", &what)?
            .as_array()
            .ok_or_else(|| format!("{what}: steps must be an array"))?;
        let mut steps = Vec::new();
        for (i, s) in steps_v.iter().enumerate() {
            let step_what = format!("{what} step {}", i + 1);
            let args = require(s, "args", &step_what)?
                .as_array()
                .ok_or_else(|| format!("{step_what}: args must be an array"))?
                .iter()
                .map(|a| {
                    a.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{step_what}: args must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let prepare = match s.get("prepare") {
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| format!("{step_what}: prepare must be a boolean"))?,
            };
            steps.push(Step {
                prepare,
                setup: parse_setup(s.get("setup"), &area, &step_what)?,
                args,
                env: str_map(s.get("env"), &step_what)?,
                cwd: s.get("cwd").and_then(|v| v.as_str()).map(str::to_string),
                stdin: s.get("stdin").and_then(|v| v.as_str()).map(str::to_string),
                color: s.get("color").and_then(|v| v.as_bool()),
            });
        }
        let setup = parse_setup(c.get("setup"), &area, &name)?;
        out.push(Case {
            mock_embed: c
                .get("mockEmbed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            name,
            engine_only: c
                .get("engineOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            unix_only: c.get("unixOnly").and_then(|v| v.as_bool()).unwrap_or(false),
            posix_only: c
                .get("posixOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            setup,
            steps,
        });
    }
    Ok(Suite {
        area,
        route,
        log_prefix,
        files,
        norm_text,
        cases: out,
    })
}

/// A pid that is certainly not running: the runner's own binary, asked to
/// exit at once (the TypeScript runner spawns a short-lived node).
fn dead_pid() -> u32 {
    let exe = std::env::current_exe().expect("current exe");
    let mut child = Command::new(exe)
        .arg("--dead-pid")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dead-pid child");
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// The start token of a pid — the same string the engine's liveness probe
/// produces (lib/processLiveness.ts), so a seeded `running` turn this runner
/// wrote reads as live to both engines. Linux: field 22 of /proc/<pid>/stat;
/// macOS: `ps -o lstart=`; Windows: the GetProcessTimes creation time in the
/// ISO shape (start tokens compare by instant, so the wmic shape is not
/// needed).
fn pid_start_token(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let tail = stat.get(stat.rfind(')').map_or(0, |i| i + 2)..)?;
        tail.split(' ').nth(19).map(str::to_string)
    }
    #[cfg(windows)]
    {
        win_start_token(pid)
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!t.is_empty()).then_some(t)
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(windows)]
fn win_start_token(pid: u32) -> Option<String> {
    type Handle = *mut core::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const core::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn SystemTimeToFileTime(st: *const SystemTime, ft: *mut FileTime) -> i32;
    }

    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut times = [FileTime::default(); 4];
    // SAFETY: plain Win32 calls on a handle we own and close.
    let (ok, created) = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let [c, e, k, u] = &mut times;
        let ok = GetProcessTimes(h, c, e, k, u);
        CloseHandle(h);
        (ok, times[0])
    };
    let raw = (u64::from(created.high) << 32) | u64::from(created.low);
    if ok == 0 || raw == 0 {
        return None;
    }
    let mut st = SystemTime::default();
    let mut local = SystemTime::default();
    let mut lft = FileTime::default();
    // SAFETY: out-pointers to locals; a NULL zone means the active one.
    let offset = unsafe {
        if FileTimeToSystemTime(&created, &mut st) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut local) == 0
            || SystemTimeToFileTime(&local, &mut lft) == 0
        {
            return None;
        }
        let lr = (u64::from(lft.high) << 32) | u64::from(lft.low);
        let diff = lr as i64 - raw as i64;
        i32::try_from((diff + 300_000_000).div_euclid(600_000_000)).ok()?
    };
    // PowerShell's round-trip shape: 2026-12-19T17:20:04.069169+01:00.
    let micros = (raw as i64 - FILETIME_UNIX_EPOCH as i64).div_euclid(10);
    let local_us = micros + i64::from(offset) * 60_000_000;
    let secs = local_us.div_euclid(1_000_000);
    let frac = local_us.rem_euclid(1_000_000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    let (h, mi, se) = (t / 3600, t / 60 % 60, t % 60);
    let sign = if offset < 0 { '-' } else { '+' };
    let a = offset.unsigned_abs();
    Some(format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{se:02}.{frac:06}0{sign}{:02}:{:02}",
        a / 60,
        a % 60
    ))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (civil_from_days).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// `new Date(Date.now() - agoMs).toISOString()`.
fn iso_ago(ago_ms: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ms = now.as_millis() as i64 - ago_ms as i64;
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

fn hex_run(b: &[u8], i: usize, n: usize) -> Option<usize> {
    let end = i + n;
    (end <= b.len()
        && b[i..end]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(end)
}

fn uuid_at(b: &[u8], i: usize) -> Option<usize> {
    let mut p = hex_run(b, i, 8)?;
    for n in [4, 4, 4, 12] {
        if b.get(p) != Some(&b'-') {
            return None;
        }
        p = hex_run(b, p + 1, n)?;
    }
    Some(p)
}

/// Replace UUIDs with `<UUID>` (runner.ts snapshot).
fn replace_uuids(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = uuid_at(b, i) {
            out.push_str("<UUID>");
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Replace the data-format tokens in an argument, env value, path or file
/// body: `<HOME>` the case home, `<SELF_PID>` this runner's pid, `<ISO:n>`
/// the ISO instant n ms ago, `<LOCK:label>` the lock file name for a named
/// workspace.
fn subst_tokens(text: &str, home: &str) -> String {
    let mut out = text.replace("<HOME>", home);
    out = out.replace("<SELF_PID>", &std::process::id().to_string());
    if out.contains("<BACKUP_FILE>") {
        if let Some(name) = first_backup_name(Path::new(home)) {
            let path = Path::new(home)
                .join("data")
                .join("phantombot")
                .join("backups")
                .join(name);
            out = out.replace("<BACKUP_FILE>", &path.to_string_lossy());
        }
    }
    for label in LABELS {
        let token = format!("<LOCK:{label}>");
        if out.contains(&token) {
            out = out.replace(&token, &lock_file_name(home, label));
        }
    }
    while let Some(start) = out.find("<ISO:") {
        let rest = &out[start + 5..];
        let Some(end) = rest.find('>') else { break };
        let Ok(ago) = rest[..end].parse::<u64>() else {
            break;
        };
        out.replace_range(start..start + 5 + end + 1, &iso_ago(ago));
    }
    out
}

/// The restore point a case took: the first `memory.<stamp>.sqlite` in the
/// backups directory (runner.ts `backupFile(ctx)`).
fn first_backup_name(home: &Path) -> Option<String> {
    let dir = home.join("data").join("phantombot").join("backups");
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_backup_name(name))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// `memory.<YYYYMMDD>T<HHMMSS>Z.sqlite`.
fn is_backup_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("memory.") else {
        return false;
    };
    let Some(stamp) = rest.strip_suffix(".sqlite") else {
        return false;
    };
    let bytes = stamp.as_bytes();
    bytes.len() == 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'Z'
}

/// A named directory under the case home that setup can write to.
fn setup_dir(home: &str, name: &str) -> Result<PathBuf, String> {
    let base = Path::new(home);
    match name {
        "home" => Ok(base.to_path_buf()),
        "stateDir" => Ok(base.join("state")),
        "statePhantombotDir" => Ok(base.join("state").join("phantombot")),
        "lockDir" => Ok(base.join("state").join("phantombot").join("workspaces")),
        "turnDir" => Ok(base.join("state").join("phantombot").join("turns")),
        "configDir" => Ok(base.join("config")),
        "dataDir" => Ok(base.join("data")),
        relative
            if relative.contains('/')
                && relative.split('/').all(|part| {
                    !part.is_empty() && part != "." && part != ".." && !part.contains(['\\', ':'])
                }) =>
        {
            Ok(base.join(relative))
        }
        other => Err(format!("unknown setup dir \"{other}\"")),
    }
}

fn write_file(dir: &Path, name: &str, body: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("setup write {:?}: {e}", dir))?;
    let path = dir.join(name);
    fs::write(&path, body).map_err(|e| format!("setup write {:?}: {e}", path))?;
    Ok(path)
}

/// This runner's own process record (runner.ts `me()`), as ordered JSON
/// entries: pid, and the start token when the platform can tell.
fn me_entries() -> Vec<(String, OJson)> {
    let pid = std::process::id();
    let mut v = vec![("pid".to_string(), OJson::from_u64(u64::from(pid)))];
    if let Some(t) = pid_start_token(pid) {
        v.push(("pid_start".to_string(), OJson::from_str(&t)));
    }
    v
}

/// Apply a case's declarative setup before its first step.
fn apply_setup(ops: &[SetupOp], home: &Path) -> Result<(), String> {
    let home_s = home.to_string_lossy().into_owned();
    for op in ops {
        match op {
            SetupOp::RemoveFixtureFile { path } => {
                fs::remove_file(setup_dir(&home_s, path)?)
                    .map_err(|error| format!("remove fixture {path}: {error}"))?;
            }
            SetupOp::MarkFixtureModified { path } => {
                let file = setup_dir(&home_s, path)?;
                let modified = SystemTime::now() + Duration::from_secs(60);
                fs::File::options()
                    .write(true)
                    .open(file)
                    .and_then(|file| file.set_times(fs::FileTimes::new().set_modified(modified)))
                    .map_err(|error| format!("mark fixture modified {path}: {error}"))?;
            }
            SetupOp::ClearIndexVersion { persona } => {
                memory_snapshot::clear_index_version(home, persona)?;
            }
            SetupOp::SeedTasks(tasks) => tasks.seed(home)?,
            SetupOp::SeedIndexedTurn(turn) => turn.seed(home)?,
            SetupOp::SeedIndexVector(vector) => vector.seed(home)?,
            SetupOp::SeedDrawer {
                persona,
                id,
                kind,
                content,
                status,
            } => {
                memory_snapshot::seed_drawer(home, persona, id, kind, content, status)?;
            }
            SetupOp::SeedVault {
                persona,
                identity_file,
                secrets,
            } => vault_snapshot::seed_vault(home, persona, identity_file.as_deref(), secrets)
                .map_err(|err| format!("seed vault: {err}"))?,
            SetupOp::PoisonVaultRow { persona, name } => {
                vault_snapshot::poison_row(home, persona, name)
                    .map_err(|err| format!("seed unreadable vault row: {err}"))?
            }
            SetupOp::SeedEnvVault { secrets } => vault_snapshot::seed(home, secrets)
                .map_err(|err| format!("seed env vault: {err}"))?,
            SetupOp::Mkdir { dir } => fs::create_dir_all(setup_dir(&home_s, dir)?)
                .map_err(|e| format!("mkdir {dir}: {e}"))?,
            SetupOp::SeedTurn { id, state } => {
                let mut rec: Vec<(String, OJson)> = vec![
                    ("id".into(), OJson::from_str(id)),
                    ("persona".into(), OJson::from_str("kai")),
                    (
                        "conversation".into(),
                        OJson::from_str("phantomchat:dm:seed"),
                    ),
                    ("origin".into(), OJson::from_str("channel")),
                ];
                match state.as_str() {
                    "running" => {
                        rec.extend(me_entries());
                        rec.push(("started_at".into(), OJson::from_str(&iso_ago(60_000))));
                    }
                    "finished" => {
                        rec.extend(me_entries());
                        rec.push(("started_at".into(), OJson::from_str(&iso_ago(120_000))));
                        rec.push(("finished_at".into(), OJson::from_str(&iso_ago(60_000))));
                        rec.push(("status".into(), OJson::from_str("succeeded")));
                    }
                    "dead" => {
                        rec.push(("pid".into(), OJson::from_u64(u64::from(dead_pid()))));
                        rec.push(("started_at".into(), OJson::from_str(&iso_ago(60_000))));
                    }
                    // "expired" — runner.ts's remaining branch: a dead pid
                    // started three hours ago.
                    _ => {
                        rec.push(("pid".into(), OJson::from_u64(u64::from(dead_pid()))));
                        rec.push((
                            "started_at".into(),
                            OJson::from_str(&iso_ago(3 * 3_600_000)),
                        ));
                    }
                }
                let dir = setup_dir(&home_s, "turnDir")?;
                write_file(&dir, &format!("{id}.json"), &OJson::Object(rec).to_json())?;
            }
            SetupOp::SeedLock {
                label,
                fields,
                ago_ms,
            } => {
                let ws = Path::new(&home_s).join("ws").join(label);
                let ws_s = ws.to_string_lossy().into_owned();
                let mut rec: Vec<(String, OJson)> = vec![
                    ("workspace".into(), OJson::from_str(&ws_s)),
                    ("persona".into(), OJson::from_str("kai")),
                    (
                        "conversation".into(),
                        OJson::from_str("phantomchat:dm:seed"),
                    ),
                    ("pid".into(), OJson::from_u64(u64::from(dead_pid()))),
                    ("acquired_at".into(), OJson::from_str(&iso_ago(*ago_ms))),
                ];
                // `{...fields}` keeps an existing key's place and appends new
                // ones, as the TypeScript object spread does.
                for (k, v) in fields {
                    if let Some(e) = rec.iter_mut().find(|(ek, _)| ek == k) {
                        e.1 = v.clone();
                    } else {
                        rec.push((k.clone(), v.clone()));
                    }
                }
                let dir = setup_dir(&home_s, "lockDir")?;
                write_file(
                    &dir,
                    &lock_file_name(&home_s, label),
                    &OJson::Object(rec).to_json(),
                )?;
            }
            SetupOp::SeedTicket { label, owner } => {
                let dir = setup_dir(&home_s, "lockDir")?;
                let n = match owner.as_str() {
                    "live" => 1,
                    "dead" => 2,
                    "none" => 3,
                    "none-old" => 4,
                    other => return Err(format!("unknown seedTicket owner \"{other}\"")),
                };
                let name = format!(
                    "{}.guard.00000000-0000-4000-8000-00000000000{n}",
                    lock_file_name(&home_s, label)
                );
                let body = match owner.as_str() {
                    "live" => {
                        let mut rec: Vec<(String, OJson)> =
                            vec![("token".into(), OJson::from_str("seed"))];
                        rec.extend(me_entries());
                        rec.push(("at".into(), OJson::from_str(&iso_ago(0))));
                        OJson::Object(rec).to_json()
                    }
                    "dead" => {
                        let rec: Vec<(String, OJson)> = vec![
                            ("token".into(), OJson::from_str("seed")),
                            ("pid".into(), OJson::from_u64(u64::from(dead_pid()))),
                            ("at".into(), OJson::from_str(&iso_ago(0))),
                        ];
                        OJson::Object(rec).to_json()
                    }
                    _ => "not a ticket".to_string(),
                };
                let path = write_file(&dir, &name, &body)?;
                if owner == "none-old" {
                    let old = SystemTime::now() - Duration::from_secs(120);
                    if let Ok(f) = fs::File::options().write(true).open(&path) {
                        let _ = f.set_times(fs::FileTimes::new().set_modified(old));
                    }
                }
            }
            SetupOp::Write { dir, name, body } => {
                let d = setup_dir(&home_s, dir)?;
                let name = subst_tokens(name, &home_s);
                let mut body = subst_tokens(body, &home_s);
                if body.contains("<MOCK_EMBED_PORT>") {
                    let port = fs::read_to_string(home.join("mock-port"))
                        .map_err(|error| format!("read mock embedder port: {error}"))?;
                    body = body.replace("<MOCK_EMBED_PORT>", &port);
                }
                write_file(&d, &name, &body)?;
            }
            SetupOp::Chmod { dir, mode } => {
                let d = setup_dir(&home_s, dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&d, fs::Permissions::from_mode(*mode))
                        .map_err(|e| format!("setup chmod {:?}: {e}", d))?;
                }
                #[cfg(not(unix))]
                let _ = (d, mode);
            }
        }
    }
    Ok(())
}

/// One file body as runner.ts `normFileBody` prints it: JSON in the order the
/// writer wrote it, with pid, start token, ticket token, home and timestamps
/// folded; anything that is not a JSON object is left raw.
fn norm_file_body(body: &str, home: &str) -> String {
    let Ok(parsed) = serde_json::from_str::<OJson>(body) else {
        return format!("<raw> {body}");
    };
    let OJson::Object(entries) = parsed else {
        return format!("<json> {body}");
    };
    let mut out: Vec<(String, OJson)> = Vec::new();
    for (k, v) in entries {
        let nv = if k == "pid" && matches!(v, OJson::Value(Value::Number(_))) {
            OJson::from_str("<PID>")
        } else if k == "pid_start" && v.as_str().is_some() {
            OJson::from_str("<START>")
        } else if k == "token" && v.as_str().is_some() {
            if v.as_str() == Some("seed") {
                v
            } else {
                OJson::from_str("<UUID>")
            }
        } else if let Some(s) = v.as_str() {
            let s = replace_iso(&s.replace(home, "<HOME>"));
            OJson::from_str(&s.replace('\\', "/"))
        } else {
            v
        };
        out.push((k, nv));
    }
    OJson::Object(out).to_json()
}

/// One state directory as the default snapshot lists it, sorted: file names
/// with lock hashes and UUIDs folded, then the normalised body.
fn snapshot_dir(dir: &Path, home: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut shown = name;
        for label in LABELS {
            let hash = lock_file_name(home, label);
            if let Some(rest) = shown.strip_prefix(&hash) {
                shown = format!("lock:{label}.json{rest}");
            }
        }
        shown = replace_uuids(&shown);
        let body = fs::read_to_string(entry.path()).unwrap_or_else(|_| "<unreadable>".to_string());
        out.push(format!("{shown} {}", norm_file_body(&body, home)));
    }
    out.sort();
    out
}

/// Strip ANSI SGR/CSI sequences (the TS runner's `\x1b\[[0-9;?]*[A-Za-z]`).
fn strip_ansi(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b && i + 1 < b.len() && b[i + 1] == b'[' {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';' || b[j] == b'?') {
                j += 1;
            }
            if j < b.len() && b[j].is_ascii_alphabetic() {
                i = j + 1;
                continue;
            }
        }
        // Copy one UTF-8 character.
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// True when `bytes` has at least one ANSI colour sequence (the TS runner's
/// `/\x1b\[[0-9;]*m/`).
fn has_color(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == 0x1b && b[i + 1] == b'[' {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';') {
                j += 1;
            }
            if j < b.len() && b[j] == b'm' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Replace ISO timestamps (`\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z`)
/// with `<TIME>`.
fn replace_iso(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = iso_at(b, i) {
            out.push_str("<TIME>");
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn digits_at(b: &[u8], i: usize, n: usize) -> Option<usize> {
    let end = i + n;
    (end <= b.len() && b[i..end].iter().all(u8::is_ascii_digit)).then_some(end)
}

fn iso_at(b: &[u8], i: usize) -> Option<usize> {
    let mut p = digits_at(b, i, 4)?;
    for sep in *b"--" {
        if b.get(p) != Some(&sep) {
            return None;
        }
        p = digits_at(b, p + 1, 2)?;
    }
    if b.get(p) != Some(&b'T') {
        return None;
    }
    p = digits_at(b, p + 1, 2)?;
    if b.get(p) != Some(&b':') {
        return None;
    }
    p = digits_at(b, p + 1, 2)?;
    if b.get(p) != Some(&b':') {
        return None;
    }
    p = digits_at(b, p + 1, 2)?;
    if b.get(p) == Some(&b'.') {
        let mut q = p + 1;
        while q < b.len() && b[q].is_ascii_digit() {
            q += 1;
        }
        if q > p + 1 {
            p = q;
        }
    }
    (b.get(p) == Some(&b'Z')).then_some(p + 1)
}

/// The lock file name the engine derives for a named workspace: the first 32
/// hex chars of sha256 of its absolute path + ".json" (runner.ts lockName).
fn lock_file_name(home: &str, label: &str) -> String {
    let ws = Path::new(home).join("ws").join(label);
    let mut hasher = Sha256::new();
    hasher.update(ws.to_string_lossy().as_bytes());
    let mut hex = String::new();
    for b in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    format!("{}.json", &hex[..32])
}

/// The same text with the case's home shown as `<HOME>` (both separators) and
/// a named workspace's lock file as `lock:<label>.json`.
fn norm_path(v: &str, home: &str) -> String {
    let mut out = v.replace(home, "<HOME>");
    let slashed = home.replace('\\', "/");
    if slashed != home {
        out = out.replace(&slashed, "<HOME>");
    }
    for label in LABELS {
        let name = lock_file_name(home, label);
        if out.contains(&name) {
            out = out.replace(&name, &format!("lock:{label}.json"));
        }
    }
    out
}

fn norm_text(text: &str, home: &str, log_prefix: &str) -> String {
    // JSON-escaped Windows paths inside log lines.
    let escaped_home = serde_json::to_string(home).unwrap_or_default();
    let escaped_home = escaped_home.trim_matches('"').to_string();
    let stripped = strip_ansi(text).replace("\r\n", "\n");
    let mut lines: Vec<String> = Vec::new();
    for line in stripped.split('\n') {
        if line.starts_with('{') {
            if let Ok(OJson::Object(mut parsed)) = serde_json::from_str::<OJson>(line) {
                let is_log = parsed
                    .iter()
                    .any(|(k, v)| k == "level" && matches!(v, OJson::Value(Value::String(_))))
                    && parsed
                        .iter()
                        .any(|(k, v)| k == "msg" && matches!(v, OJson::Value(Value::String(_))));
                if is_log {
                    let msg = parsed
                        .iter()
                        .find(|(k, _)| k == "msg")
                        .and_then(|(_, v)| match v {
                            OJson::Value(Value::String(s)) => Some(s.as_str()),
                            _ => None,
                        })
                        .unwrap_or("");
                    if !msg.starts_with(log_prefix) {
                        continue;
                    }
                    parsed.retain(|(k, _)| k != "ts");
                    for (k, v) in parsed.iter_mut() {
                        if k == "error" {
                            *v = OJson::Value(Value::String("<ERROR>".to_string()));
                        } else if let OJson::Value(Value::String(s)) = v {
                            // Before it is escaped again below, or a Windows
                            // separator ends up as two slashes.
                            *s = norm_path(s, home).replace('\\', "/");
                        }
                    }
                    // Re-emitted in the order the engine wrote its keys (the
                    // recorded expectations carry JSON.stringify's order).
                    let body = OJson::Object(parsed).to_string();
                    lines.push(replace_iso(&format!("[log] {body}")));
                    continue;
                }
            }
        }
        let mut keep = norm_path(line, home);
        if !escaped_home.is_empty() {
            keep = keep.replace(&escaped_home, "<HOME>");
        }
        lines.push(replace_iso(&keep));
    }
    lines.join("\n").replace('\\', "/")
}

/// The TypeScript suite's own `normText`, applied to a step's normalised
/// stdout/stderr after the shared normalisation.
fn apply_suite_norm(step: Value, norm: Option<&str>) -> Value {
    let normalize = match norm {
        Some("stamp") => fold_stamp,
        Some("tasks") => tasks_snapshot::normalize_text,
        _ => return step,
    };
    let mut out = step;
    for field in ["stdout", "stderr"] {
        if let Some(text) = out[field].as_str() {
            out[field] = Value::String(normalize(text));
        }
    }
    out
}

/// `\d{8}T\d{6}Z` → `<STAMP>`: a backup or restore point's name carries the
/// second it was taken.
pub fn fold_stamp(text: &str) -> String {
    use std::sync::LazyLock;
    static STAMP: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\d{8}T\d{6}Z").unwrap());
    STAMP.replace_all(text, "<STAMP>").into_owned()
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

fn impl_of(spec: &str) -> Impl {
    Impl {
        argv: vec![absolute(Path::new(spec)).to_string_lossy().into_owned()],
        env: BTreeMap::new(),
    }
}

/// True for the packaged app whose front door answers a bare `--help`.
fn is_packaged_app(imp: &Impl) -> bool {
    let name = exe_name(imp).to_ascii_lowercase();
    name == "phantomyard-ai" || name == "phantomyard-ai.exe"
}

fn exe_name(imp: &Impl) -> String {
    Path::new(&imp.argv[0])
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Cases that cannot run here.
fn skipped(case: &Case, imp: &Impl, alt: Option<&Impl>) -> bool {
    let alt_app = alt.map(is_packaged_app).unwrap_or(false);
    if case.engine_only && (is_packaged_app(imp) || alt_app) {
        return true;
    }
    if case.unix_only && cfg!(windows) {
        return true;
    }
    if !case.posix_only {
        return false;
    }
    cfg!(windows) || is_root()
}

fn child_env(home: &Path, imp: &Impl, step: &Step) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        // Non-Unicode env values (rare) are skipped rather than panicking.
        let (Ok(k), Ok(v)) = (k.into_string(), v.into_string()) else {
            continue;
        };
        if PASS_ENV.iter().any(|w| w.eq_ignore_ascii_case(&k)) {
            env.insert(k, v);
        }
    }
    let home_s = home.to_string_lossy().into_owned();
    let tmp = home.join("tmp");
    let _ = fs::create_dir_all(&tmp);
    let pairs: Vec<(&str, String)> = vec![
        ("HOME", home_s.clone()),
        ("USERPROFILE", home_s.clone()),
        (
            "XDG_CONFIG_HOME",
            home.join("config").to_string_lossy().into_owned(),
        ),
        (
            "XDG_DATA_HOME",
            home.join("data").to_string_lossy().into_owned(),
        ),
        (
            "XDG_STATE_HOME",
            home.join("state").to_string_lossy().into_owned(),
        ),
        (
            "XDG_CACHE_HOME",
            home.join("cache").to_string_lossy().into_owned(),
        ),
        ("TMPDIR", tmp.to_string_lossy().into_owned()),
        ("TEMP", tmp.to_string_lossy().into_owned()),
        ("TMP", tmp.to_string_lossy().into_owned()),
        ("PHANTOMBOT_LOG_LEVEL", "debug".to_string()),
    ];
    for (k, v) in pairs {
        env.insert(k.to_string(), v);
    }
    for (k, v) in &imp.env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in &step.env {
        env.insert(k.clone(), subst_tokens(v, &home_s));
    }
    env
}

fn temp_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "pb-contract-{}-{}-{tag}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(base.join("ws").join("rel")).expect("create home");
    // TS canonicalises the temp home (`realpathSync.native(mkdtempSync(...))`):
    // on macOS /var/folders is a symlink to /private/var, and HOME must be the
    // path engine code that canonicalises prints, or `<HOME>` misses.
    let base = fs::canonicalize(&base).unwrap_or(base);
    strip_verbatim(base)
}

/// `std::fs::canonicalize` returns the Windows verbatim form `\\?\C:\...`,
/// which Node's realpathSync never prints; stripping it keeps HOME, `<HOME>`
/// and the lock-name hashes identical to the TS runner.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

fn run_step(
    home: &Path,
    imp: &Impl,
    step: &Step,
    route: &str,
    log_prefix: &str,
    case: &str,
    idx: usize,
) -> Result<Value, String> {
    let env = child_env(home, imp, step);
    // Node's `join(home, step.cwd)` appends cwd as a segment even when it
    // starts with a separator; `Path::join` would replace the home.
    let cwd = match &step.cwd {
        Some(c) => {
            let c = subst_tokens(c, &home.to_string_lossy());
            home.join(c.trim_start_matches(['/', '\\']))
        }
        None => home.to_path_buf(),
    };
    let home_s = home.to_string_lossy().into_owned();
    let mut cmd = Command::new(&imp.argv[0]);
    cmd.args(&imp.argv[1..]);
    for a in &step.args {
        cmd.arg(subst_tokens(a, &home_s));
    }
    cmd.current_dir(&cwd);
    cmd.env_clear();
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if step.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "case \"{case}\" step {}: cannot run {}: {e}",
            idx + 1,
            imp.argv[0]
        )
    })?;
    // Drain stdout/stderr and feed stdin from threads, as spawnSync does: a
    // child that writes more than a pipe buffer while its stdin is still being
    // written must not deadlock the runner.
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || read_all(out_pipe));
    let err_thread = std::thread::spawn(move || read_all(err_pipe));
    if let Some(input) = &step.stdin {
        if let Some(mut stdin) = child.stdin.take() {
            let data = input.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
        }
    }
    let deadline = Instant::now() + STEP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "case \"{case}\" step {}: timed out after {}s",
                        idx + 1,
                        STEP_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("case \"{case}\" step {}: {e}", idx + 1)),
        }
    };
    let stdout = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
    if let Some(want_color) = step.color {
        let got = has_color(&stdout) || has_color(&stderr);
        if got != want_color {
            return Err(format!(
                "case \"{case}\" step {}: expected {}, got {}",
                idx + 1,
                if want_color {
                    "ANSI colour"
                } else {
                    "plain text"
                },
                if got { "colour" } else { "no colour" }
            ));
        }
    }
    let normalize = |text| {
        let text = norm_text(text, &home_s, log_prefix);
        if route == "judge" {
            return judge_snapshot::normalize_output(&text);
        }
        if route == "memory" {
            return memory_snapshot::normalize_output(&text);
        }
        if !matches!(route, "reply-mode" | "env" | "vault") {
            return text;
        }
        let mut text = text
            .split('\n')
            .filter(|line| {
                !(line.starts_with(char::is_whitespace) && line.trim_start().starts_with("at "))
            })
            .collect::<Vec<_>>()
            .join("\n");
        if route == "vault" {
            static TOML_REASON: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"(Invalid TOML document: ).*").unwrap()
                });
            text = TOML_REASON.replace_all(&text, "${1}<REASON>").into_owned();
        }
        while text.contains("\n\n\n") {
            text = text.replace("\n\n\n", "\n\n");
        }
        text
    };
    Ok(json!({
        "exit": status.code().map(Value::from).unwrap_or(Value::Null),
        "stdout": normalize(&stdout),
        "stderr": normalize(&stderr),
    }))
}

fn read_all<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

/// One case: fresh home, the declarative setup, every step in order, then
/// the files it left (the default workspace/turn snapshot, or none).
fn run_case(suite: &Suite, case: &Case, imp: &Impl, alt: Option<&Impl>) -> Result<Value, String> {
    let home = temp_home(&suite.area);
    let home_s = home.to_string_lossy().into_owned();
    let _mock = if case.mock_embed {
        match mock_embed::MockEmbed::start(&home) {
            Ok(mock) => Some(mock),
            Err(error) => {
                let _ = fs::remove_dir_all(&home);
                return Err(format!("start mock embedder: {error}"));
            }
        }
    } else {
        None
    };
    if let Err(e) = apply_setup(&case.setup, &home) {
        let _ = fs::remove_dir_all(&home);
        return Err(e);
    }
    let mut steps: Vec<Value> = Vec::new();
    let mut failure: Option<String> = None;
    for (i, step) in case.steps.iter().enumerate() {
        let run = match (alt, step.prepare, steps.len() % 2) {
            (Some(a), false, 1) => a,
            _ => imp,
        };
        if let Err(e) = apply_setup(&step.setup, &home) {
            failure = Some(e);
            break;
        }
        match run_step(
            &home,
            run,
            step,
            &suite.route,
            &suite.log_prefix,
            &case.name,
            i,
        ) {
            Ok(v) if step.prepare => {
                if v["exit"].as_i64() != Some(0) {
                    failure = Some(format!(
                        "{}: preparation step {} failed: {v}",
                        case.name,
                        i + 1
                    ));
                    break;
                }
            }
            Ok(v) => steps.push(apply_suite_norm(v, suite.norm_text.as_deref())),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    let files = match suite.files.as_str() {
        "env" => vault_snapshot::snapshot(&home, false)
            .map(|personas| json!({ "personas": personas }))
            .map_err(|err| format!("env vault snapshot: {err}")),
        "vault" => vault_snapshot::snapshot(&home, true)
            .map(|personas| {
                let legacy: Vec<_> = [
                    ".env",
                    ".env.migrated-to-vault",
                    "config/phantombot/.env",
                    "config/phantombot/.env.migrated-to-vault",
                ]
                .into_iter()
                .filter(|path| home.join(path).exists())
                .collect();
                json!({ "personas": personas, "legacy": legacy })
            })
            .map_err(|err| format!("vault snapshot: {err}")),
        "judge" => judge_snapshot::snapshot(&home).map(|memory| json!({ "memory": memory })),
        "memory" => memory_snapshot::snapshot(&home),
        "memory-writes" => memory_snapshot::writes_snapshot(&home),
        "tasks" => tasks_snapshot::snapshot(&home),
        "none" => Ok(json!({})),
        "reply-mode" => {
            let state: Vec<_> = [
                "state/phantombot/reply-mode-overrides.json",
                "custom-state.json",
            ]
            .into_iter()
            .filter_map(|name| {
                let body = fs::read_to_string(home.join(name)).ok()?;
                let body = replace_iso(&body.replace(&home_s, "<HOME>"));
                Some(format!("{name} {body}"))
            })
            .collect();
            Ok(json!({ "state": state }))
        }
        _ => Ok(json!({
            "workspaces": snapshot_dir(
                &home.join("state").join("phantombot").join("workspaces"),
                &home_s,
            ),
            "turns": snapshot_dir(
                &home.join("state").join("phantombot").join("turns"),
                &home_s,
            ),
        })),
    };
    // A setup chmod can leave the lock dir read-only; make cleanup possible.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(
            home.join("state").join("phantombot").join("workspaces"),
            fs::Permissions::from_mode(0o755),
        );
    }
    let _ = fs::remove_dir_all(&home);
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(json!({ "steps": steps, "files": files? }))
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Asked for by dead_pid(): exit at once so the parent holds a pid that
    // is certainly not running.
    if args.len() == 1 && args[0] == "--dead-pid" {
        std::process::exit(0);
    }
    let opt = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let impl_spec = opt("--impl");
    let alt_spec = opt("--alt");
    let record = args.iter().any(|a| a == "--record");
    let mut suites: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--impl" | "--alt" => i += 2,
            a if a.starts_with("--") => i += 1,
            a => {
                suites.push(a.to_string());
                i += 1;
            }
        }
    }
    let (Some(impl_spec), false) = (impl_spec, suites.is_empty()) else {
        eprintln!(
            "usage: phantomyard-contract --impl <binary> [--alt <binary>] [--record] <suite.json>..."
        );
        std::process::exit(2);
    };
    let mut failed = 0usize;
    for suite_path in &suites {
        let path_buf = absolute(Path::new(suite_path.as_str()));
        let path = path_buf.as_path();
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("cannot read {suite_path}: {e}");
                std::process::exit(1);
            }
        };
        let suite = match parse_suite(&text, path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("suite {suite_path}: {e}");
                std::process::exit(1);
            }
        };
        let expected_path = path.with_file_name(format!("{}.expected.json", suite.area));
        let expected_text = match fs::read_to_string(&expected_path) {
            Ok(t) => t,
            // A new area has no answers yet.
            Err(e) if record && e.kind() == std::io::ErrorKind::NotFound => "{}".to_string(),
            Err(e) => {
                eprintln!("expected {expected_path:?}: {e}");
                std::process::exit(1);
            }
        };
        let (expected, mut answers): (Value, OJson) = match serde_json::from_str(&expected_text)
            .and_then(|v| Ok((v, serde_json::from_str(&expected_text)?)))
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("expected {expected_path:?}: {e}");
                std::process::exit(1);
            }
        };
        let mut recorded = 0usize;
        let imp = impl_of(&impl_spec);
        let alt = alt_spec.as_deref().map(impl_of);
        let mut mismatches = 0usize;
        let mut ran = 0usize;
        for case in &suite.cases {
            if skipped(case, &imp, alt.as_ref()) {
                continue;
            }
            ran += 1;
            let want = expected.get(&case.name).cloned();
            let got = match run_case(&suite, case, &imp, alt.as_ref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("✗ {}: {}: {e}", suite.area, case.name);
                    mismatches += 1;
                    continue;
                }
            };
            if want.as_ref() != Some(&got) && record {
                let got = serde_json::from_value(got).expect("an answer is plain JSON");
                answers.set(&case.name, got);
                recorded += 1;
            } else if want.as_ref() != Some(&got) {
                eprintln!("✗ {}: {}", suite.area, case.name);
                let want_text = want.unwrap_or(Value::Null);
                eprintln!("  expected: {}", pretty(&want_text).replace('\n', "\n  "));
                eprintln!("  actual:   {}", pretty(&got).replace('\n', "\n  "));
                mismatches += 1;
            }
        }
        if recorded > 0 {
            if let Err(e) = fs::write(&expected_path, answers.to_pretty_json()) {
                eprintln!("expected {expected_path:?}: {e}");
                std::process::exit(1);
            }
            println!("{}: recorded {recorded} cases", suite.area);
        }
        let alt_note = match &alt {
            Some(a) => format!(" alternating with {}", a.argv.join(" ")),
            None => String::new(),
        };
        println!(
            "{}: {}/{} cases match ({}{alt_note})",
            suite.area,
            ran - mismatches,
            ran,
            imp.argv.join(" ")
        );
        failed += mismatches;
    }
    std::process::exit(if failed > 0 { 1 } else { 0 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_is_stripped_and_colour_detected() {
        let s = "\x1b[36mhello\x1b[39m";
        assert!(has_color(s));
        assert_eq!(strip_ansi(s), "hello");
        assert!(!has_color("plain"));
    }

    #[test]
    fn iso_timestamps_become_time() {
        let s = "at 2026-12-21T23:04:05.123Z and 2026-12-21T23:04:05Z end";
        assert_eq!(replace_iso(s), "at <TIME> and <TIME> end");
        assert_eq!(replace_iso("no time here"), "no time here");
    }

    #[test]
    fn home_is_normalised_both_ways() {
        let out = norm_text("see /home/x/a and /home/x/b\r\n", "/home/x", "service:");
        assert_eq!(out, "see <HOME>/a and <HOME>/b\n");
    }

    #[test]
    fn windows_paths_in_log_lines_get_single_slashes() {
        let text = r#"{"level":"debug","msg":"service: at C:\\h\\config\\.env","workspace":"C:\\h\\ws\\a"}"#;
        let out = norm_text(text, r"C:\h", "service:");
        assert_eq!(
            out,
            r#"[log] {"level":"debug","msg":"service: at <HOME>/config/.env","workspace":"<HOME>/ws/a"}"#
        );
    }

    #[test]
    fn log_lines_keep_the_engines_key_order() {
        // JSON.stringify keeps insertion order; the key order here is neither
        // input order (ts removed) nor alphabetical.
        let text = "{\"msg\":\"service: started\",\"pid\":7,\"level\":\"info\",\"ts\":\"2026-12-21T23:00:00Z\",\"error\":\"boom\",\"nested\":{\"z\":1,\"a\":2}}\n";
        let out = norm_text(text, "/home/x", "service:");
        assert_eq!(
            out,
            "[log] {\"msg\":\"service: started\",\"pid\":7,\"level\":\"info\",\"error\":\"<ERROR>\",\"nested\":{\"z\":1,\"a\":2}}\n"
        );
    }

    #[test]
    fn whole_floats_print_like_json_stringify() {
        let out = OJson::Object(vec![
            ("a".to_string(), OJson::Value(Value::from(1.0))),
            ("b".to_string(), OJson::Value(Value::from(1.5))),
        ]);
        assert_eq!(out.to_string(), "{\"a\":1,\"b\":1.5}");
    }

    #[test]
    fn lock_file_names_become_lock_labels() {
        // Same values runner.ts computes for /home/x (sha256, first 32 hex).
        let text =
            "lock /home/x/state/phantombot/workspaces/b815906dbd24a0e5fb1b915d60ebf2bf.json\n";
        let out = norm_text(text, "/home/x", "service:");
        assert_eq!(out, "lock <HOME>/state/phantombot/workspaces/lock:a.json\n");
    }

    #[test]
    fn log_lines_keep_only_the_suites_prefix() {
        let text = concat!(
            "{\"level\":\"info\",\"msg\":\"service: started\",\"ts\":\"2026-12-21T23:00:00Z\",\"n\":1}\n",
            "{\"level\":\"info\",\"msg\":\"other: noise\",\"ts\":\"2026-12-21T23:00:00Z\"}\n",
            "plain line\n"
        );
        let out = norm_text(text, "/home/x", "service:");
        assert_eq!(
            out,
            concat!(
                "[log] {\"level\":\"info\",\"msg\":\"service: started\",\"n\":1}\n",
                "plain line\n"
            )
        );
    }

    #[test]
    fn root_help_suite_data_file_parses() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contract/root-help.suite.json");
        let text = fs::read_to_string(&path).expect("root-help.suite.json");
        let suite = parse_suite(&text, &path).expect("suite parses");
        assert_eq!(suite.area, "root-help");
        assert_eq!(suite.log_prefix, "rootHelp:");
        assert_eq!(suite.files, "none");
        assert_eq!(suite.cases.len(), 7);
        assert_eq!(suite.cases.iter().map(|c| c.steps.len()).sum::<usize>(), 17);
        assert!(suite.cases[0].engine_only);
        assert!(!suite.cases[2].engine_only);
    }

    #[test]
    fn root_help_suite_case_names_match_its_expectations() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contract");
        let path = dir.join("root-help.suite.json");
        let suite = parse_suite(&fs::read_to_string(&path).unwrap(), &path).unwrap();
        let expected: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("root-help.expected.json")).unwrap())
                .unwrap();
        // Both sides sorted: the expectation file's key order is not part of
        // the contract (the suite's own order is the source of truth).
        let mut keys: Vec<String> = expected.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let mut names: Vec<String> = suite.cases.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, keys);
    }

    #[test]
    fn skip_flags_follow_the_impl() {
        let plain = Impl {
            argv: vec!["/bin/phantomyard-native".to_string()],
            env: BTreeMap::new(),
        };
        let app = Impl {
            argv: vec!["/bin/phantomyard-ai".to_string()],
            env: BTreeMap::new(),
        };
        let mut case = parse_suite(
            r#"{"area":"x","logPrefix":"x:","files":"none","cases":[{"name":"c","engineOnly":true,"steps":[]}]}"#,
            Path::new("x.suite.json"),
        )
        .unwrap()
        .cases
        .remove(0);
        assert!(skipped(&case, &app, None));
        assert!(skipped(&case, &plain, Some(&app)));
        assert!(!skipped(&case, &plain, None));
        case.engine_only = false;
        assert!(!skipped(&case, &app, None));
        case.unix_only = true;
        assert_eq!(skipped(&case, &plain, None), cfg!(windows));
    }

    #[test]
    fn recording_replaces_a_case_in_place_and_adds_new_ones_last() {
        let mut answers: OJson =
            serde_json::from_str(r#"{"b":{"steps":[]},"a":{"steps":[1]}}"#).unwrap();
        let new = |text: &str| serde_json::from_str::<OJson>(text).unwrap();
        answers.set("b", new(r#"{"steps":[2]}"#));
        answers.set("c", new("{}"));
        assert_eq!(
            answers.to_json(),
            r#"{"b":{"steps":[2]},"a":{"steps":[1]},"c":{}}"#
        );
    }

    #[test]
    fn a_suite_with_a_setup_hook_is_refused() {
        let text = r#"{"area":"x","logPrefix":"x:","files":"none","cases":[{"name":"c","setup":"x","steps":[]}]}"#;
        let err = match parse_suite(text, Path::new("x.suite.json")) {
            Ok(_) => panic!("a setup hook must be refused"),
            Err(e) => e,
        };
        assert!(err.contains("setup"), "{err}");
    }

    #[test]
    fn workspace_suite_parses_as_data_with_declarative_setup() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contract");
        let path = dir.join("workspace.suite.json");
        let suite = parse_suite(&fs::read_to_string(&path).unwrap(), &path).unwrap();
        assert_eq!(suite.files, "snapshot");
        let expected: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("workspace.expected.json")).unwrap())
                .unwrap();
        let mut keys: Vec<String> = expected.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let mut names: Vec<String> = suite.cases.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, keys);
        assert!(suite.cases.iter().any(|c| {
            c.setup
                .iter()
                .any(|op| matches!(op, SetupOp::SeedLock { .. }))
        }));
    }

    #[test]
    fn snapshot_defaults_and_unknown_files_are_handled() {
        let text = r#"{"area":"x","logPrefix":"x:","cases":[{"name":"c","steps":[]}]}"#;
        let suite = parse_suite(text, Path::new("x.suite.json")).unwrap();
        assert_eq!(suite.files, "snapshot");
        assert_eq!(suite.route, "x");
        let bad = r#"{"area":"x","logPrefix":"x:","files":"custom","cases":[]}"#;
        let err = parse_suite(bad, Path::new("x.suite.json")).err().unwrap();
        assert!(err.contains("custom"), "{err}");
        let td = r#"{"area":"x","logPrefix":"x:","files":"none","cases":[{"name":"c","teardown":true,"steps":[]}]}"#;
        assert!(parse_suite(td, Path::new("x.suite.json")).is_err());
        let op = r#"{"area":"x","logPrefix":"x:","cases":[{"name":"c","setup":[{"op":"bogus"}],"steps":[]}]}"#;
        assert!(parse_suite(op, Path::new("x.suite.json")).is_err());
    }

    #[test]
    fn iso_instants_and_token_substitution() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        let now = iso_ago(0);
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z'));
        let out = subst_tokens("<HOME>/ws/a <SELF_PID> <LOCK:a> <ISO:0>", "/h");
        assert!(out.starts_with("/h/ws/a "), "{out}");
        assert!(out.contains(&std::process::id().to_string()));
        assert!(out.contains(&lock_file_name("/h", "a")));
        assert!(out.ends_with('Z'));
        assert_eq!(
            replace_uuids("x.guard.00000000-0000-4000-8000-000000000001"),
            "x.guard.<UUID>"
        );
        assert_eq!(replace_uuids("not-a-uuid-00000000"), "not-a-uuid-00000000");
    }

    #[test]
    fn file_bodies_normalise_like_the_ts_runner() {
        let body = r#"{"workspace":"/h/ws/a","persona":"kai","pid":42,"acquired_at":"2026-12-21T23:00:00.000Z"}"#;
        assert_eq!(
            norm_file_body(body, "/h"),
            r#"{"workspace":"<HOME>/ws/a","persona":"kai","pid":"<PID>","acquired_at":"<TIME>"}"#
        );
        let turn = r#"{"id":"t-1","pid":7,"pid_start":"12345","status":"succeeded"}"#;
        assert_eq!(
            norm_file_body(turn, "/h"),
            r#"{"id":"t-1","pid":"<PID>","pid_start":"<START>","status":"succeeded"}"#
        );
        assert_eq!(
            norm_file_body(r#"{"token":"seed"}"#, "/h"),
            r#"{"token":"seed"}"#
        );
        assert_eq!(
            norm_file_body(r#"{"token":"abc"}"#, "/h"),
            r#"{"token":"<UUID>"}"#
        );
        assert_eq!(norm_file_body("{not json", "/h"), "<raw> {not json");
        assert_eq!(norm_file_body("[1,2]", "/h"), "<json> [1,2]");
    }

    #[test]
    fn a_declarative_setup_writes_its_state_before_the_steps() {
        let case = Case {
            mock_embed: false,
            name: "c".into(),
            engine_only: false,
            unix_only: false,
            posix_only: false,
            setup: vec![
                SetupOp::SeedTurn {
                    id: "t-1".into(),
                    state: "running".into(),
                },
                SetupOp::SeedLock {
                    label: "a".into(),
                    fields: vec![("turn_id".into(), OJson::from_str("t-1"))],
                    ago_ms: 60_000,
                },
            ],
            steps: vec![],
        };
        let home = temp_home("setup-test");
        let home_s = home.to_string_lossy().into_owned();
        apply_setup(&case.setup, &home).unwrap();
        let turn = fs::read_to_string(home.join("state/phantombot/turns/t-1.json")).unwrap();
        assert!(
            turn.starts_with(
                "{\"id\":\"t-1\",\"persona\":\"kai\",\"conversation\":\"phantomchat:dm:seed\",\"origin\":\"channel\",\"pid\":"
            ),
            "{turn}"
        );
        assert!(turn.contains("\"started_at\":\""), "{turn}");
        let lock_path = home
            .join("state/phantombot/workspaces")
            .join(lock_file_name(&home_s, "a"));
        let lock = fs::read_to_string(&lock_path).unwrap();
        assert!(lock.contains("\"turn_id\":\"t-1\""), "{lock}");
        let snap = snapshot_dir(&home.join("state/phantombot/workspaces"), &home_s);
        assert!(
            snap[0].starts_with("lock:a.json {\"workspace\":\"<HOME>/ws/a\""),
            "{snap:?}"
        );
        assert!(snap[0].contains("\"pid\":\"<PID>\""), "{snap:?}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn memory_writes_suite_parses_as_data_with_its_stamp_norm() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contract");
        let path = dir.join("memory-writes.suite.json");
        let suite = parse_suite(&fs::read_to_string(&path).unwrap(), &path).unwrap();
        assert_eq!(suite.files, "memory-writes");
        assert_eq!(suite.route, "memory");
        assert_eq!(suite.norm_text.as_deref(), Some("stamp"));
        let expected: Value = serde_json::from_str(
            &fs::read_to_string(dir.join("memory-writes.expected.json")).unwrap(),
        )
        .unwrap();
        let mut keys: Vec<String> = expected.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let mut names: Vec<String> = suite.cases.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, keys);
        assert!(suite.cases.iter().any(|c| c
            .steps
            .iter()
            .any(|s| s.args.iter().any(|a| a == "<BACKUP_FILE>"))));
        let bad = r#"{"area":"x","logPrefix":"x:","normText":"lower","cases":[]}"#;
        let err = parse_suite(bad, Path::new("x.suite.json")).err().unwrap();
        assert!(err.contains("lower"), "{err}");
    }

    #[test]
    fn stamps_fold_and_backup_names_are_recognised() {
        assert_eq!(
            fold_stamp("memory.20261226T033000Z.sqlite"),
            "memory.<STAMP>.sqlite"
        );
        assert_eq!(
            fold_stamp("no stamp 2026-12-26T03:30:00Z"),
            "no stamp 2026-12-26T03:30:00Z"
        );
        assert!(is_backup_name("memory.20261226T033000Z.sqlite"));
        assert!(!is_backup_name("memory.sqlite"));
        assert!(!is_backup_name("memory.20261226T033000Z.sqlite.tmp"));
        assert!(!is_backup_name(".memory.20261226T033000Z.sqlite"));
        let home = temp_home("backup-token");
        let backups = home.join("data/phantombot/backups");
        fs::create_dir_all(&backups).unwrap();
        fs::write(backups.join("memory.20261226T033000Z.sqlite"), b"x").unwrap();
        fs::write(backups.join(".hidden"), b"x").unwrap();
        let out = subst_tokens("restore --from <BACKUP_FILE>", &home.to_string_lossy());
        assert!(
            out.ends_with("data/phantombot/backups/memory.20261226T033000Z.sqlite"),
            "{out}"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn every_suite_case_names_match_its_expectations() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contract");
        let mut checked = 0;
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json")
                || !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with(".suite.json")
            {
                continue;
            }
            let suite = parse_suite(&fs::read_to_string(&path).unwrap(), &path).unwrap();
            let expected_path = path.with_file_name(format!("{}.expected.json", suite.area));
            let expected: Value =
                serde_json::from_str(&fs::read_to_string(&expected_path).unwrap()).unwrap();
            let mut keys: Vec<String> = expected.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            let mut names: Vec<String> = suite.cases.iter().map(|c| c.name.clone()).collect();
            names.sort();
            assert_eq!(names, keys, "{}", suite.area);
            // A recording must not reformat the cases it leaves alone.
            let text = fs::read_to_string(&expected_path)
                .unwrap()
                .replace("\r\n", "\n");
            let answers: OJson = serde_json::from_str(&text).unwrap();
            assert!(answers.to_pretty_json() == text, "{} differs", suite.area);
            checked += 1;
        }
        assert_eq!(checked, 21);
    }
}

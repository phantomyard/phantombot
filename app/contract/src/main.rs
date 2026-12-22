//! The contract runner in Rust (app/PLAN.md R7): suites and their recorded
//! expectations as DATA FILES, so the suites outlive the TypeScript engine.
//!
//! A suite is `tests/contract/<area>.suite.json`, checked into the tree next
//! to its expectations `tests/contract/<area>.expected.json` (recorded from
//! the TypeScript engine by `tests/contract/run.ts --impl ts --record`). Each
//! case runs a real binary against a throwaway home and compares exit code,
//! normalised stdout/stderr and the files left behind — the same comparison
//! the TypeScript runner makes, so both runners accept the same expectations.
//!
//!   phantomyard-contract --impl ts tests/contract/root-help.suite.json
//!   phantomyard-contract --impl app/target/debug/phantomyard-native \
//!       --alt ts tests/contract/root-help.suite.json
//!
//! `ts` is this tree's engine (`bun src/index.ts`, resolved from the suite
//! file). `--alt` runs every other step on a second binary. Exits 1 on any
//! mismatch.
//!
//! Slice 1 (R7): step-only suites with `"files": "none"`. A suite that needs
//! a setup hook, seeded state or the default workspace/turn snapshot is
//! refused by name — it still runs under `tests/contract/run.ts` until the
//! data format grows those pieces. The skip flags (`engineOnly`, `fallback`,
//! `unixOnly`, `posixOnly`) are honoured the same way as the TS runner.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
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
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    stdin: Option<String>,
    color: Option<bool>,
}

struct Case {
    name: String,
    engine_only: bool,
    fallback: bool,
    unix_only: bool,
    posix_only: bool,
    steps: Vec<Step>,
}

struct Suite {
    area: String,
    route: String,
    log_prefix: String,
    files: String,
    cases: Vec<Case>,
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(|v| v.as_str())
}

fn str_map(v: Option<&Value>) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let Some(v) = v else { return Ok(out) };
    let obj = v.as_object().ok_or("env must be an object")?;
    for (k, val) in obj {
        out.insert(
            k.clone(),
            val.as_str()
                .ok_or("env values must be strings")?
                .to_string(),
        );
    }
    Ok(out)
}

fn parse_suite(text: &str, path: &Path) -> Result<Suite, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| format!("{path:?}: {e}"))?;
    let obj = root.as_object().ok_or("suite must be an object")?;
    let area = str_field(obj, "area")
        .ok_or("suite: area is required")?
        .to_string();
    let route = str_field(obj, "route").unwrap_or(&area).to_string();
    let log_prefix = str_field(obj, "logPrefix")
        .ok_or("suite: logPrefix is required")?
        .to_string();
    let files = str_field(obj, "files").unwrap_or("snapshot").to_string();
    if files != "none" {
        return Err(format!(
            "{area}: files \"{files}\" is not supported by the Rust runner yet (step-only suites with \"files\": \"none\")"
        ));
    }
    let cases = obj
        .get("cases")
        .and_then(|v| v.as_array())
        .ok_or("suite: cases is required")?;
    let mut out = Vec::new();
    for c in cases {
        let c = c.as_object().ok_or("case must be an object")?;
        let name = str_field(c, "name")
            .ok_or("case: name is required")?
            .to_string();
        // The skip flags (engineOnly, fallback, unixOnly, posixOnly) are part
        // of the data format; a setup/teardown hook is not yet.
        for unsupported in ["setup", "teardown"] {
            if c.contains_key(unsupported) {
                return Err(format!(
                    "{area}: case \"{name}\" uses \"{unsupported}\", not in the data format yet"
                ));
            }
        }
        let steps_v = c
            .get("steps")
            .and_then(|v| v.as_array())
            .ok_or("case: steps is required")?;
        let mut steps = Vec::new();
        for s in steps_v {
            let s = s.as_object().ok_or("step must be an object")?;
            let args = s
                .get("args")
                .and_then(|v| v.as_array())
                .ok_or("step: args is required")?
                .iter()
                .map(|a| {
                    a.as_str()
                        .map(str::to_string)
                        .ok_or("step: args must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?;
            steps.push(Step {
                args,
                env: str_map(s.get("env")).map_err(|e| format!("{area}: case \"{name}\": {e}"))?,
                cwd: str_field(s, "cwd").map(str::to_string),
                stdin: str_field(s, "stdin").map(str::to_string),
                color: s.get("color").and_then(|v| v.as_bool()),
            });
        }
        out.push(Case {
            name,
            engine_only: c
                .get("engineOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            fallback: c.get("fallback").and_then(|v| v.as_bool()).unwrap_or(false),
            unix_only: c.get("unixOnly").and_then(|v| v.as_bool()).unwrap_or(false),
            posix_only: c
                .get("posixOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            steps,
        });
    }
    Ok(Suite {
        area,
        route,
        log_prefix,
        files,
        cases: out,
    })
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
                            *s = norm_path(s, home);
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

fn bun_argv(suite_path: &Path) -> Vec<String> {
    let root = absolute(suite_path)
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let entry = root.join("src").join("index.ts");
    let bun = std::env::var("BUN").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_default();
        let candidate = Path::new(&home).join(".bun").join("bin").join("bun");
        if candidate.exists() {
            candidate.to_string_lossy().into_owned()
        } else {
            "bun".to_string()
        }
    });
    vec![bun, entry.to_string_lossy().into_owned()]
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

fn impl_of(spec: &str, suite_path: &Path) -> Impl {
    if spec == "ts" {
        Impl {
            argv: bun_argv(suite_path),
            env: BTreeMap::new(),
        }
    } else {
        let argv = vec![absolute(Path::new(spec)).to_string_lossy().into_owned()];
        Impl {
            argv,
            env: BTreeMap::new(),
        }
    }
}

/// True for the bare Rust engine (`phantomyard-native`), which has no
/// TypeScript to hand a fallback to.
fn is_bare_native(imp: &Impl) -> bool {
    exe_name(imp).eq_ignore_ascii_case("phantomyard-native")
        || exe_name(imp).eq_ignore_ascii_case("phantomyard-native.exe")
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

/// Cases that cannot run here — the TS runner's `skipped()`.
fn skipped(case: &Case, imp: &Impl, alt: Option<&Impl>) -> bool {
    let alt_native = alt.map(is_bare_native).unwrap_or(false);
    let alt_app = alt.map(is_packaged_app).unwrap_or(false);
    if case.fallback && (is_bare_native(imp) || alt_native) {
        return true;
    }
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

fn child_env(home: &Path, imp: &Impl, step: &Step, route: &str) -> BTreeMap<String, String> {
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
        ("PHANTOMYARD_CONTRACT_ROUTE", route.to_string()),
    ];
    for (k, v) in pairs {
        env.insert(k.to_string(), v);
    }
    for (k, v) in &imp.env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in &step.env {
        env.insert(k.clone(), v.replace("<HOME>", &home_s));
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
    let env = child_env(home, imp, step, route);
    // Node's `join(home, step.cwd)` appends cwd as a segment even when it
    // starts with a separator; `Path::join` would replace the home.
    let cwd = match &step.cwd {
        Some(c) => home.join(c.trim_start_matches(['/', '\\'])),
        None => home.to_path_buf(),
    };
    let mut cmd = Command::new(&imp.argv[0]);
    cmd.args(&imp.argv[1..]).args(&step.args);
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
    let home_s = home.to_string_lossy().into_owned();
    Ok(json!({
        "exit": status.code().map(Value::from).unwrap_or(Value::Null),
        "stdout": norm_text(&stdout, &home_s, log_prefix),
        "stderr": norm_text(&stderr, &home_s, log_prefix),
    }))
}

fn read_all<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

/// One case: fresh home, every step in order, then the files it left.
fn run_case(suite: &Suite, case: &Case, imp: &Impl, alt: Option<&Impl>) -> Result<Value, String> {
    if suite.files != "none" {
        return Err(format!(
            "suite files mode \"{}\" is not supported by the Rust runner yet",
            suite.files
        ));
    }
    let home = temp_home(&suite.area);
    let mut steps: Vec<Value> = Vec::new();
    let mut failure: Option<String> = None;
    for (i, step) in case.steps.iter().enumerate() {
        let run = match (alt, i % 2) {
            (Some(a), 1) => a,
            _ => imp,
        };
        match run_step(
            &home,
            run,
            step,
            &suite.route,
            &suite.log_prefix,
            &case.name,
            i,
        ) {
            Ok(v) => steps.push(v),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    let _ = fs::remove_dir_all(&home);
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(json!({ "steps": steps, "files": {} }))
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let impl_spec = opt("--impl").unwrap_or_else(|| "ts".to_string());
    let alt_spec = opt("--alt");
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
    if suites.is_empty() {
        eprintln!(
            "usage: phantomyard-contract --impl <ts|binary> [--alt <ts|binary>] <suite.json>..."
        );
        std::process::exit(2);
    }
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
        let expected: Value = match fs::read_to_string(&expected_path)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("expected {expected_path:?}: {e}");
                std::process::exit(1);
            }
        };
        let imp = impl_of(&impl_spec, path);
        let alt = alt_spec.as_deref().map(|s| impl_of(s, path));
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
            if want.as_ref() != Some(&got) {
                eprintln!("✗ {}: {}", suite.area, case.name);
                let want_text = want.unwrap_or(Value::Null);
                eprintln!("  expected: {}", pretty(&want_text).replace('\n', "\n  "));
                eprintln!("  actual:   {}", pretty(&got).replace('\n', "\n  "));
                mismatches += 1;
            }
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
        assert_eq!(suite.cases.len(), 6);
        assert_eq!(suite.cases.iter().map(|c| c.steps.len()).sum::<usize>(), 13);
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
        let bun = Impl {
            argv: vec!["/bin/bun".to_string(), "src/index.ts".to_string()],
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
        assert!(!skipped(&case, &bun, None));
        assert!(!skipped(&case, &plain, None));
        case.engine_only = false;
        case.fallback = true;
        assert!(skipped(&case, &plain, None));
        assert!(!skipped(&case, &bun, None));
        case.fallback = false;
        case.unix_only = true;
        assert_eq!(skipped(&case, &bun, None), cfg!(windows));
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
}

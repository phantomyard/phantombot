//! `phantombot vault list|get|set|unset|exec` (src/cli/vault.ts), ported
//! (S3), with the command tree, help, usage errors and parser in Rust since
//! R7 (`crate::cli`).
//!
//! What still goes back to TypeScript: `exec` off Unix (the Windows Job
//! Object tree kill), every vault Rust may not open as-is (see [`resolve`]),
//! and a row that will not decrypt. `vaultMigrate` (the legacy plaintext
//! import) stays TypeScript.

mod exec;
pub(crate) mod identity;
pub(crate) mod resolve;
pub(crate) mod store;
pub mod tracking;

#[cfg(test)]
mod testvec;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed, RawStr};
use crate::version;
use std::cell::RefCell;
use std::io::{IsTerminal, Read, Write};

pub(crate) struct Args<'a> {
    pub(crate) positionals: Vec<&'a str>,
    flags: Vec<(&'a str, Option<&'a str>)>,
}

/// A value the engine's parser would read the same way: not empty, not
/// flag-like, not numeric-looking (mri turns `007` into `7`).
pub(crate) fn plain_value(v: &str) -> bool {
    !v.is_empty() && !v.starts_with('-') && !looks_numeric(v)
}

fn looks_numeric(s: &str) -> bool {
    let t = crate::js::trim(s);
    !t.is_empty() && t.parse::<f64>().is_ok()
}

/// Positionals (at most `max`) and the allowed flags, or `None` for any
/// shape the native parser does not take. `numeric` flags may carry a plain
/// decimal integer.
pub(crate) fn parse<'a>(
    args: &'a [String],
    max: usize,
    valued: &[&str],
    numeric: &[&str],
    boolean: &[&str],
) -> Option<Args<'a>> {
    parse_repeatable(args, max, valued, numeric, boolean, &[])
}

/// [`parse`], where the `repeatable` flags (also named in `valued`) may be
/// given more than once; read them with [`Args::values`].
pub(crate) fn parse_repeatable<'a>(
    args: &'a [String],
    max: usize,
    valued: &[&str],
    numeric: &[&str],
    boolean: &[&str],
    repeatable: &[&str],
) -> Option<Args<'a>> {
    let mut out = Args {
        positionals: vec![],
        flags: vec![],
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(flag) = a.strip_prefix("--") {
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (flag, None),
            };
            if !repeatable.contains(&name) && out.flags.iter().any(|(n, _)| *n == name) {
                return None;
            }
            if valued.contains(&name) || numeric.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i).map(String::as_str)?
                    }
                };
                let ok = if numeric.contains(&name) {
                    !value.is_empty()
                        && value.len() <= 6
                        && value.bytes().all(|b| b.is_ascii_digit())
                } else {
                    plain_value(value)
                };
                if !ok {
                    return None;
                }
                out.flags.push((name, Some(value)));
            } else if boolean.contains(&name) && inline.is_none() {
                out.flags.push((name, None));
            } else {
                return None;
            }
        } else if !plain_value(a) || out.positionals.len() == max {
            return None;
        } else {
            out.positionals.push(a);
        }
        i += 1;
    }
    Some(out)
}

impl<'a> Args<'a> {
    pub(crate) fn value(&self, name: &str) -> Option<&'a str> {
        self.flags
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, v)| *v)
    }

    /// Every value given for a repeatable flag, in order.
    pub(crate) fn values(&self, name: &str) -> Vec<&'a str> {
        self.flags
            .iter()
            .filter(|(n, _)| *n == name)
            .filter_map(|(_, v)| *v)
            .collect()
    }

    /// Used by the R1g backup and R2 task-add gates, which parse their own
    /// args with [`parse`].
    pub(crate) fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| *n == name)
    }
}

/// `ENV_VAR_NAME`: `/^[A-Z_][A-Z0-9_]*$/i`.
fn env_var_name(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(crate) fn out(text: &str) {
    if capture_push(text, Side::Out) {
        return;
    }
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

pub(crate) fn err(text: &str) {
    if capture_push(text, Side::Err) {
        return;
    }
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(text.as_bytes());
    let _ = e.flush();
}

/// Which stream an [`out`] / [`err`] write belongs to, for [`capture_output`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Out,
    Err,
}

thread_local! {
    /// In-process capture stack for the `pbot_*` tool runner
    /// ([`crate::pbot_runner`]): while a capture is active on this thread,
    /// [`out`] and [`err`] append to its buffers instead of the process
    /// streams, so the shared action layer keeps ONE code path (the CLI prints
    /// to stdout/stderr, the tool runner collects the same text).
    static CAPTURE: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// Append to the active capture on this thread; `false` when there is none
/// (the write goes to the real stream).
fn capture_push(text: &str, side: Side) -> bool {
    CAPTURE.with(|c| {
        let mut stack = c.borrow_mut();
        match stack.last_mut() {
            Some((o, e)) => {
                if side == Side::Out {
                    o.push_str(text);
                } else {
                    e.push_str(text);
                }
                true
            }
            None => false,
        }
    })
}

/// Run `f` with [`out`] / [`err`] captured on this thread, returning its value
/// and the two streams' text. The previous capture state is restored on
/// return, so a nested capture collects its own output and hands it back to
/// its caller (an enclosing capture never sees the inner text — the bytes
/// went to one place, as they do on a real stream).
pub(crate) fn capture_output<T>(f: impl FnOnce() -> T) -> (T, String, String) {
    CAPTURE.with(|c| c.borrow_mut().push((String::new(), String::new())));
    let value = f();
    let (captured_out, captured_err) = CAPTURE.with(|c| c.borrow_mut().pop()).unwrap_or_default();
    (value, captured_out, captured_err)
}

/// A leaf handler's hand-over to TypeScript: never a real process exit code,
/// caught by [`run`] and turned into `None`.
const HAND_OVER: i32 = i32::MIN;

const SET_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: true,
        description: "Secret name (e.g. GITHUB_TOKEN)",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "value",
        kind: ArgKind::Positional,
        required: false,
        description: "Value to store; omit to read from stdin",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "allowEmpty",
        kind: ArgKind::Boolean,
        required: false,
        description: "Allow omitted-value stdin to store an empty value",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description:
            "Persona whose vault to use. Defaults to PHANTOMBOT_PERSONA / default persona.",
        default: None,
        alias: None,
    },
];

const GET_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: true,
        description: "Secret name to read",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona whose vault to use.",
        default: None,
        alias: None,
    },
];

const LIST_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona whose vault to use.",
    default: None,
    alias: None,
}];

const EXEC_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "command",
        kind: ArgKind::Positional,
        required: true,
        description: "Shell command (quoted), run with bash -c",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "secrets",
        kind: ArgKind::String,
        required: false,
        description: "Comma-separated secret names to expose, e.g. GITHUB_CLASSIC_TOKEN",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "timeout",
        kind: ArgKind::String,
        required: false,
        description: "Seconds before the command is killed (default 120, max 600)",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona whose vault to use.",
        default: None,
        alias: None,
    },
];

const UNSET_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: true,
        description: "Secret name to remove",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona whose vault to use.",
        default: None,
        alias: None,
    },
];

fn set_run(a: &Parsed) -> i32 {
    let name = a.text("name").unwrap_or_default();
    let value = a.text("value");
    let host = match resolve::host() {
        Some(h) => h,
        None => return HAND_OVER,
    };
    match set(
        &host,
        &name,
        value.as_deref(),
        a.is_true("allowEmpty"),
        a.truthy_text("persona").as_deref(),
        None,
    ) {
        Some(c) => c,
        None => HAND_OVER,
    }
}

fn get_run(a: &Parsed) -> i32 {
    let name = a.text("name").unwrap_or_default();
    let vault = match resolve::host().and_then(|h| h.target(a.truthy_text("persona").as_deref())) {
        Some(v) => v,
        None => return HAND_OVER,
    };
    match get(&vault, &name, None) {
        Some(c) => c,
        None => HAND_OVER,
    }
}

fn list_run(a: &Parsed) -> i32 {
    let vault = match resolve::host().and_then(|h| h.target(a.truthy_text("persona").as_deref())) {
        Some(v) => v,
        None => return HAND_OVER,
    };
    list(&vault, None)
}

fn unset_run(a: &Parsed) -> i32 {
    let name = a.text("name").unwrap_or_default();
    let host = match resolve::host() {
        Some(h) => h,
        None => return HAND_OVER,
    };
    if !env_var_name(&name) {
        err(&format!("'{name}' is not a valid env var name.\n"));
        return 2;
    }
    match host.target(a.truthy_text("persona").as_deref()) {
        Some(vault) => unset(&vault, &name, None),
        None => HAND_OVER,
    }
}

fn exec_run(a: &Parsed) -> i32 {
    let command = a.text("command").unwrap_or_default();
    let host = match resolve::host() {
        Some(h) => h,
        None => return HAND_OVER,
    };
    // TypeScript: `args.timeout !== undefined ? Number(args.timeout) : undefined`.
    // mri parses `--no-timeout` as `timeout = false` and Number(false) is 0,
    // which the [1, MAX] clamp turns into a 1s timeout.
    let timeout = match a.str_value("timeout") {
        RawStr::Absent => None,
        RawStr::Str(s) => Some(s.to_string()),
        RawStr::Other if a.is_false_flag("timeout") => Some("0".to_string()),
        RawStr::Other => return HAND_OVER,
    };
    match exec::run(
        &host,
        &command,
        a.truthy_text("secrets").unwrap_or_default().split(','),
        exec::timeout_seconds(timeout.as_deref()),
        a.truthy_text("persona").as_deref(),
        None,
    ) {
        Some(c) => c,
        None => HAND_OVER,
    }
}

/// `runVaultExec` for the `pbot_vault` tool. `env` is the TURN's env: the
/// command must see the turn's tier, which the host process's env does not
/// carry. `None` where [`run`] would hand over.
pub(crate) fn exec_in_env(
    command: &str,
    secrets: &[String],
    timeout_s: Option<f64>,
    persona: Option<&str>,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<i32> {
    if cfg!(windows) {
        return None;
    }
    exec::run(
        &resolve::host()?,
        command,
        secrets.iter().map(String::as_str),
        exec::clamp_timeout(timeout_s),
        persona,
        Some(env),
    )
}

const SET: CommandDef = CommandDef {
    name: "set",
    description: "Add or update the NAME=value entry in the vault.",
    args: SET_ARGS,
    subcommands: &[],
    run: Some(set_run),
};

const GET: CommandDef = CommandDef {
    name: "get",
    description: "Print the value of NAME from the vault.",
    args: GET_ARGS,
    subcommands: &[],
    run: Some(get_run),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List secret names in the vault (values not printed).",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(list_run),
};

const EXEC: CommandDef = CommandDef {
    name: "exec",
    description:
        "Run COMMAND with only the named secrets in its env; prints its output, never the values.",
    args: EXEC_ARGS,
    subcommands: &[],
    run: Some(exec_run),
};

const UNSET: CommandDef = CommandDef {
    name: "unset",
    description: "Remove NAME from the vault.",
    args: UNSET_ARGS,
    subcommands: &[],
    run: Some(unset_run),
};

const VAULT: CommandDef = CommandDef {
    name: "vault",
    description: "Manage the encrypted secrets vault. Pipe values in to keep them out of argv.",
    args: &[],
    subcommands: &[SET, GET, LIST, EXEC, UNSET],
    run: None,
};

/// `vault <sub> ...` (without the leading `vault`). `None` when TypeScript
/// must answer: `exec` off Unix, or a vault Rust may not open as-is.
pub fn run(args: &[String]) -> Option<i32> {
    if cfg!(windows)
        && args
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(|a| a == "exec")
            .unwrap_or(false)
    {
        return None;
    }
    let code = cli::run_command(
        &VAULT,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

/// `env` alias runners (src/cli/env.ts, R7): the same vault runners with no
/// `--persona`/`--allow-empty` and no stdin value, so `phantombot env ...`
/// behaves exactly like `phantombot vault ...` after its deprecation notice.
///
/// `pre` runs right before this side writes anything, once every hand-over
/// point has passed: `env` prints its deprecation notice there so a call
/// TypeScript answers never prints it twice.
fn call_pre(pre: Option<&dyn Fn()>) {
    if let Some(p) = pre {
        p();
    }
}

pub(crate) fn alias_list(pre: &dyn Fn()) -> Option<i32> {
    let vault = resolve::host()?.target(None)?;
    Some(list(&vault, Some(pre)))
}

pub(crate) fn alias_get(name: &str, pre: &dyn Fn()) -> Option<i32> {
    let vault = resolve::host()?.target(None)?;
    get(&vault, name, Some(pre))
}

pub(crate) fn alias_unset(name: &str, pre: &dyn Fn()) -> Option<i32> {
    let host = resolve::host()?;
    if !env_var_name(name) {
        // The check precedes the vault open; the answer is the same either
        // way, so the notice goes out with it.
        call_pre(Some(pre));
        err(&format!("'{name}' is not a valid env var name.\n"));
        return Some(2);
    }
    let vault = host.target(None)?;
    Some(unset(&vault, name, Some(pre)))
}

pub(crate) fn alias_set(name: &str, value: Option<&str>, pre: &dyn Fn()) -> Option<i32> {
    let host = resolve::host()?;
    set(&host, name, value, false, None, Some(pre))
}

fn io_failure(e: rusqlite::Error) -> i32 {
    err(&format!("phantombot vault: {e}\n"));
    1
}

fn list(vault: &store::Vault, pre: Option<&dyn Fn()>) -> i32 {
    call_pre(pre);
    match vault.list() {
        Err(e) => io_failure(e),
        Ok(names) if names.is_empty() => {
            out("(no entries in the vault)\n");
            0
        }
        Ok(names) => {
            let mut text = String::new();
            for n in names {
                text.push_str(&n);
                text.push('\n');
            }
            out(&text);
            0
        }
    }
}

/// `None` for a row that will not decrypt: TypeScript's thrown error and its
/// exit are the contract there, so it answers.
fn get(vault: &store::Vault, name: &str, pre: Option<&dyn Fn()>) -> Option<i32> {
    let result = match vault.get(name) {
        Ok(Some(Err(store::Undecryptable))) => return None,
        other => other,
    };
    call_pre(pre);
    Some(match result {
        Err(e) => io_failure(e),
        Ok(None) => {
            err(&format!("{name} not set\n"));
            1
        }
        Ok(Some(Ok(v))) => {
            out(&format!("{v}\n"));
            0
        }
        Ok(Some(Err(store::Undecryptable))) => unreachable!("handled before the notice"),
    })
}

fn unset(vault: &store::Vault, name: &str, pre: Option<&dyn Fn()>) -> i32 {
    call_pre(pre);
    match vault.unset(name) {
        Err(e) => io_failure(e),
        Ok(()) => {
            out(&format!("removed {name} from the vault\n"));
            0
        }
    }
}

/// `runVaultSet`. The name checks come before stdin is read and before any
/// vault is opened, exactly as in TypeScript.
fn set(
    host: &resolve::Host,
    name: &str,
    value: Option<&str>,
    allow_empty: bool,
    persona: Option<&str>,
    pre: Option<&dyn Fn()>,
) -> Option<i32> {
    if !env_var_name(name) {
        call_pre(pre);
        err(&format!(
            "'{name}' is not a valid env var name (alphanumerics + underscore, must start with letter or underscore).\n"
        ));
        return Some(2);
    }
    if resolve::is_config_owned_mirror(name) {
        call_pre(pre);
        err(&format!(
            "{name} is a setting, not a secret: it now lives in config.toml and the vault is no longer read for it. Run `phantombot harness` (or `/model` in chat) to set it, or edit [harnesses] in config.toml directly.\n"
        ));
        return Some(2);
    }
    if resolve::is_routing_name(name) {
        call_pre(pre);
        err(&format!(
            "{name} routes a process to a phantom, so a phantom's vault is never read for it. Pass `--persona <name>`, set it in the environment phantombot starts in, or change the default with `phantombot persona`.\n"
        ));
        return Some(2);
    }
    // Resolve BEFORE reading stdin: a vault Rust will not open goes to
    // TypeScript with stdin still unread.
    let vault = host.target(persona)?;
    call_pre(pre);
    let value = match value {
        Some(v) => v.to_string(),
        None => match read_stdin(allow_empty) {
            Ok(v) => v,
            Err(msg) => {
                err(&format!("phantombot vault set: {msg}\n"));
                return Some(2);
            }
        },
    };
    Some(match vault.set(name, &value) {
        Err(e) => io_failure(e),
        Ok(()) => {
            out(&format!("saved {name} to the vault\n"));
            0
        }
    })
}

/// `readVaultValueFromStdin`.
fn read_stdin(allow_empty: bool) -> Result<String, &'static str> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err("value omitted and stdin is a TTY; pipe the value or pass it as an argument");
    }
    let mut bytes = vec![];
    // A closed or unreadable stdin reads as empty, as a finished stream does.
    let _ = stdin.lock().read_to_end(&mut bytes);
    let mut value = String::from_utf8_lossy(&bytes).into_owned();
    if value.ends_with("\r\n") {
        value.truncate(value.len() - 2);
    } else if value.ends_with('\n') {
        value.truncate(value.len() - 1);
    }
    if value.is_empty() && !allow_empty {
        return Err("stdin was empty; refusing to overwrite with an empty value (use --allow-empty if that is intended, or `vault unset NAME` to remove it)");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const MAIN: Parent = Parent {
        name: "phantombot",
        version: Some(version::VERSION),
    };
    const VAULT_PARENT: Parent = Parent {
        name: "vault",
        version: None,
    };

    /// Recorded from citty's `renderUsage` against the TypeScript CLI
    /// (src/cli/vault.ts) with NO_COLOR.
    #[test]
    fn capture_output_collects_out_and_err_and_restores_the_stream() {
        let (value, out_text, err_text) = capture_output(|| {
            out("hello\n");
            err("oops\n");
            7
        });
        assert_eq!(value, 7);
        assert_eq!(out_text, "hello\n");
        assert_eq!(err_text, "oops\n");
        // Outside a capture the real streams answer again (nothing buffered).
        let (_, out_after, err_after) = capture_output(|| ());
        assert_eq!((out_after.as_str(), err_after.as_str()), ("", ""));
    }

    #[test]
    fn capture_output_nests_and_keeps_each_capture_separate() {
        let (inner, outer_out, outer_err) = capture_output(|| {
            out("before\n");
            let inner = capture_output(|| {
                out("inner\n");
                err("inner-err\n");
                1
            });
            out("after\n");
            inner
        });
        assert_eq!(inner.0, 1);
        assert_eq!(inner.1, "inner\n");
        assert_eq!(inner.2, "inner-err\n");
        assert_eq!(outer_out, "before\nafter\n");
        assert_eq!(outer_err, "");
    }

    #[test]
    fn help_texts_match_typescript() {
        assert_eq!(
            cli::render_usage(&VAULT, Some(MAIN), false),
            "Manage the encrypted secrets vault. Pipe values in to keep them out of argv. (phantombot vault v0.1.0-dev)\n\nUSAGE `phantombot vault set|get|list|exec|unset`\n\nCOMMANDS\n\n    `set`    Add or update the NAME=value entry in the vault.                                        \n    `get`    Print the value of NAME from the vault.                                                 \n   `list`    List secret names in the vault (values not printed).                                    \n   `exec`    Run COMMAND with only the named secrets in its env; prints its output, never the values.\n  `unset`    Remove NAME from the vault.                                                             \n\nUse `phantombot vault <command> --help` for more information about a command."
        );
        assert_eq!(cli::render_usage(&SET, Some(VAULT_PARENT), false), "Add or update the NAME=value entry in the vault. (vault set)\n\nUSAGE `vault set [OPTIONS] <NAME> [VALUE]`\n\nARGUMENTS\n\n   `NAME`    Secret name (e.g. GITHUB_TOKEN)            \n  `VALUE`    Value to store; omit to read from stdin    \n\nOPTIONS\n\n  `--allowEmpty`    Allow omitted-value stdin to store an empty value                            \n     `--persona`    Persona whose vault to use. Defaults to PHANTOMBOT_PERSONA / default persona.\n");
        assert_eq!(cli::render_usage(&GET, Some(VAULT_PARENT), false), "Print the value of NAME from the vault. (vault get)\n\nUSAGE `vault get [OPTIONS] <NAME>`\n\nARGUMENTS\n\n  `NAME`    Secret name to read    \n\nOPTIONS\n\n  `--persona`    Persona whose vault to use.\n");
        assert_eq!(cli::render_usage(&LIST, Some(VAULT_PARENT), false), "List secret names in the vault (values not printed). (vault list)\n\nUSAGE `vault list [OPTIONS] `\n\nOPTIONS\n\n  `--persona`    Persona whose vault to use.\n");
        assert_eq!(cli::render_usage(&EXEC, Some(VAULT_PARENT), false), "Run COMMAND with only the named secrets in its env; prints its output, never the values. (vault exec)\n\nUSAGE `vault exec [OPTIONS] <COMMAND>`\n\nARGUMENTS\n\n  `COMMAND`    Shell command (quoted), run with bash -c    \n\nOPTIONS\n\n  `--secrets`    Comma-separated secret names to expose, e.g. GITHUB_CLASSIC_TOKEN\n  `--timeout`    Seconds before the command is killed (default 120, max 600)      \n  `--persona`    Persona whose vault to use.                                      \n");
        assert_eq!(cli::render_usage(&UNSET, Some(VAULT_PARENT), false), "Remove NAME from the vault. (vault unset)\n\nUSAGE `vault unset [OPTIONS] <NAME>`\n\nARGUMENTS\n\n  `NAME`    Secret name to remove    \n\nOPTIONS\n\n  `--persona`    Persona whose vault to use.\n");
    }

    /// citty/mri parser corner cases, recorded from `parseArgs` in the same
    /// tree (the `allowEmpty` definition is addressed as `--allow-empty`).
    #[test]
    fn parser_matches_citty() {
        let p = cli::parse_args(
            &a(&["NAME", "value", "--persona", "kai", "--allow-empty"]),
            SET_ARGS,
        )
        .unwrap();
        assert_eq!(p.text("name").as_deref(), Some("NAME"));
        assert_eq!(p.text("value").as_deref(), Some("value"));
        assert_eq!(p.truthy_text("persona").as_deref(), Some("kai"));
        assert!(p.is_true("allowEmpty"));

        // `--allowEmpty` (the declared spelling) and `--no-allow-empty` too.
        let p = cli::parse_args(&a(&["NAME", "--allowEmpty"]), SET_ARGS).unwrap();
        assert!(p.is_true("allowEmpty"));
        let p = cli::parse_args(&a(&["NAME", "--no-allow-empty"]), SET_ARGS).unwrap();
        assert!(!p.is_true("allowEmpty"));
        // Repeated flag is a list: truthy, not `=== true`.
        let p = cli::parse_args(&a(&["NAME", "--allow-empty", "--allow-empty"]), SET_ARGS).unwrap();
        assert!(p.truthy("allowEmpty"));
        assert!(!p.is_true("allowEmpty"));

        // String option followed by a non-boolean word keeps the word as a
        // positional; missing value reads as the empty string.
        let p = cli::parse_args(&a(&["N", "--persona"]), SET_ARGS).unwrap();
        assert_eq!(p.text("persona").as_deref(), Some(""));
        assert_eq!(p.truthy_text("persona"), None);

        let p = cli::parse_args(
            &a(&["echo hi", "--secrets=A,B", "--timeout", "30"]),
            EXEC_ARGS,
        )
        .unwrap();
        assert_eq!(p.truthy_text("secrets").as_deref(), Some("A,B"));
        assert_eq!(p.text("timeout").as_deref(), Some("30"));

        // Repeated string flag joins with commas (String(list)).
        let p = cli::parse_args(
            &a(&["echo hi", "--secrets", "A", "--secrets", "B"]),
            EXEC_ARGS,
        )
        .unwrap();
        assert_eq!(p.truthy_text("secrets").as_deref(), Some("A,B"));

        // Unknown flag is accepted, `--` ends the flags, positionals keep
        // their raw text (no numeric coercion).
        let p = cli::parse_args(&a(&["007", "--unknown", "x"]), LIST_ARGS).unwrap();
        assert_eq!(p.text("persona"), None);

        // Missing required positional.
        let err = cli::parse_args(&a(&[]), GET_ARGS).unwrap_err();
        assert_eq!(err, "Missing required positional argument: NAME");
        let err = cli::parse_args(&a(&[]), EXEC_ARGS).unwrap_err();
        assert_eq!(err, "Missing required positional argument: COMMAND");
    }

    #[test]
    fn help_and_errors_are_native_now() {
        // Every form is answered natively (no hand-over) — the CLI layer
        // prints usage and the error and exits 0 for --help, 1 otherwise.
        assert_eq!(run(&a(&["--help"])), Some(0));
        assert_eq!(run(&a(&["nope"])), Some(1));
        assert_eq!(run(&a(&[])), Some(1));
        assert_eq!(run(&a(&["get"])), Some(1));
    }

    #[test]
    fn js_number_matches_typescript() {
        assert_eq!(super::exec::js_number("30"), 30.0);
        assert_eq!(super::exec::js_number(""), 0.0);
        assert_eq!(super::exec::js_number(" 1.5 "), 1.5);
        assert_eq!(super::exec::js_number("1e3"), 1000.0);
        assert_eq!(super::exec::js_number("0x10"), 16.0);
        assert_eq!(super::exec::js_number("Infinity"), f64::INFINITY);
        assert!(super::exec::js_number("abc").is_nan());
        assert!(super::exec::js_number("-0x10").is_nan());
        assert!(super::exec::js_number("inf").is_nan());
        assert_eq!(super::exec::timeout_seconds(None), 120.0);
        assert_eq!(super::exec::timeout_seconds(Some("0")), 1.0);
        assert_eq!(super::exec::timeout_seconds(Some("9999")), 600.0);
        assert!(super::exec::timeout_seconds(Some("abc")).is_nan());
    }

    #[test]
    fn env_var_names_match_the_typescript_regex() {
        for ok in ["A", "_", "a_1", "GITHUB_CLASSIC_TOKEN"] {
            assert!(env_var_name(ok), "{ok}");
        }
        for bad in ["", "1A", "A-B", "A.B", "Ä", "A B"] {
            assert!(!env_var_name(bad), "{bad}");
        }
    }
}

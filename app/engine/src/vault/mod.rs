//! `phantombot vault list|get|set|unset|exec` (src/cli/vault.ts), ported (S3).
//!
//! Only the plain forms are taken: the positionals each subcommand needs,
//! `--persona` with a value, `set`'s `--allow-empty`, `exec`'s `--secrets`
//! and `--timeout`. Anything else (`--help`, a missing or extra positional,
//! `--`, a repeated or unknown flag, a flag-like or numeric-looking value) is
//! left to the TypeScript engine, so its usage text and parser quirks stay
//! exactly as they are. So is every vault Rust may not open as-is (see
//! [`resolve`]), and a row that will not decrypt. `vaultMigrate` (the legacy plaintext import)
//! stays TypeScript.

mod exec;
pub(crate) mod identity;
pub(crate) mod resolve;
pub(crate) mod store;

#[cfg(test)]
mod testvec;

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
            if out.flags.iter().any(|(n, _)| *n == name) {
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
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

pub(crate) fn err(text: &str) {
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(text.as_bytes());
    let _ = e.flush();
}

/// `vault <sub> ...` (without the leading `vault`). `None` = not a form, or
/// not a vault, taken natively.
pub fn run(args: &[String]) -> Option<i32> {
    let (sub, rest) = args.split_first()?;
    match sub.as_str() {
        "list" => {
            let a = parse(rest, 0, &["persona"], &[], &[])?;
            let vault = resolve::host()?.target(a.value("persona"))?;
            Some(list(&vault, None))
        }
        "get" => {
            let a = parse(rest, 1, &["persona"], &[], &[])?;
            let name = *a.positionals.first()?;
            let vault = resolve::host()?.target(a.value("persona"))?;
            get(&vault, name, None)
        }
        "unset" => {
            let a = parse(rest, 1, &["persona"], &[], &[])?;
            let name = *a.positionals.first()?;
            let host = resolve::host()?;
            if !env_var_name(name) {
                err(&format!("'{name}' is not a valid env var name.\n"));
                return Some(2);
            }
            let vault = host.target(a.value("persona"))?;
            Some(unset(&vault, name, None))
        }
        "set" => {
            let a = parse(rest, 2, &["persona"], &[], &["allow-empty"])?;
            let name = *a.positionals.first()?;
            let host = resolve::host()?;
            set(
                &host,
                name,
                a.positionals.get(1).copied(),
                a.has("allow-empty"),
                a.value("persona"),
                None,
            )
        }
        "exec" => {
            if cfg!(windows) {
                // The Job Object tree kill stays TypeScript for now.
                return None;
            }
            let a = parse(rest, 1, &["persona", "secrets"], &["timeout"], &[])?;
            let command = *a.positionals.first()?;
            let host = resolve::host()?;
            exec::run(
                &host,
                command,
                a.value("secrets"),
                a.value("timeout"),
                a.value("persona"),
            )
        }
        _ => None,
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

    #[test]
    fn plain_forms_are_native() {
        let args = a(&["NAME", "value", "--persona", "kai", "--allow-empty"]);
        let p = parse(&args, 2, &["persona"], &[], &["allow-empty"]).unwrap();
        assert_eq!(p.positionals, vec!["NAME", "value"]);
        assert_eq!(p.value("persona"), Some("kai"));
        assert!(p.has("allow-empty"));
        let args = a(&["echo hi", "--secrets=A,B", "--timeout", "30"]);
        let p = parse(&args, 1, &["persona", "secrets"], &["timeout"], &[]).unwrap();
        assert_eq!(p.value("secrets"), Some("A,B"));
        assert_eq!(p.value("timeout"), Some("30"));
    }

    #[test]
    fn everything_else_goes_to_the_engine() {
        let spec = |args: &[&str]| {
            parse(
                &a(args),
                2,
                &["persona", "secrets"],
                &["timeout"],
                &["allow-empty"],
            )
            .is_none()
        };
        for args in [
            vec!["N", "--help"],
            vec!["N", "v", "x"],
            vec!["--", "N"],
            vec!["N", "--persona"],
            vec!["N", "--persona="],
            vec!["N", "--persona", "-x"],
            vec!["N", "--persona", "a", "--persona", "b"],
            vec!["N", "007"],
            vec!["N", "-v"],
            vec!["N", "--allow-empty=true"],
            vec!["N", "--no-allow-empty"],
            vec!["N", "--allowEmpty"],
            vec!["N", "--timeout", "1.5"],
            vec!["N", "--timeout", "-1"],
            vec!["N", "--timeout", "abc"],
            vec!["N", "--timeout", ""],
            vec!["N", "--unknown"],
            vec![""],
        ] {
            assert!(spec(&args), "{args:?}");
        }
        assert!(run(&a(&["get"])).is_none(), "missing name");
        assert!(run(&a(&["set"])).is_none());
        assert!(run(&a(&["--help"])).is_none());
        assert!(run(&a(&["nope"])).is_none());
        assert!(run(&a(&[])).is_none());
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

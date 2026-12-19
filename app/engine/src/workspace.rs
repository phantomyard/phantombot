//! `phantombot workspace lock|unlock|status` (src/cli/workspace.ts), ported.
//!
//! Only the plain forms are taken here: one path, `--purpose`/`--persona`
//! with a value (`--x v` or `--x=v`), `--force`. Anything else (`--help`, a
//! missing or extra path, `--`, a repeated or unknown flag, a value that looks
//! like a flag) is left to the TypeScript engine, so its usage text and parser
//! quirks stay exactly as they are.

use crate::{js, workspace_lock as wl};
use std::io::Write;

struct Args<'a> {
    path: Option<&'a str>,
    flags: Vec<(&'a str, Option<&'a str>)>,
}

/// Splits `args` into at most one positional and the allowed flags. `None`
/// when the shape is anything the native parser does not take.
fn parse<'a>(args: &'a [String], valued: &[&str], boolean: &[&str]) -> Option<Args<'a>> {
    let mut out = Args {
        path: None,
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
            if valued.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i).map(String::as_str)?
                    }
                };
                // Empty, flag-like or numeric-looking values are parsed
                // differently by the engine's parser: leave them to it.
                if value.is_empty() || value.starts_with('-') || looks_numeric(value) {
                    return None;
                }
                out.flags.push((name, Some(value)));
            } else if boolean.contains(&name) && inline.is_none() {
                out.flags.push((name, None));
            } else {
                return None;
            }
        } else if a.starts_with('-') || a.is_empty() || looks_numeric(a) || out.path.is_some() {
            return None;
        } else {
            out.path = Some(a);
        }
        i += 1;
    }
    Some(out)
}

fn looks_numeric(s: &str) -> bool {
    let t = js::trim(s);
    !t.is_empty() && t.parse::<f64>().is_ok()
}

impl<'a> Args<'a> {
    fn value(&self, name: &str) -> Option<&'a str> {
        self.flags
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, v)| *v)
    }
    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| *n == name)
    }
}

/// `workspace <sub> ...` (without the leading `workspace`). `None` = not a
/// form taken natively.
pub fn run(args: &[String]) -> Option<i32> {
    let (sub, rest) = args.split_first()?;
    match sub.as_str() {
        "lock" => {
            let a = parse(rest, &["purpose", "persona"], &[])?;
            Some(lock(a.path?, a.value("purpose"), a.value("persona")))
        }
        "unlock" => {
            let a = parse(rest, &[], &["force"])?;
            Some(unlock(a.path?, a.has("force")))
        }
        "status" => {
            let a = parse(rest, &[], &[])?;
            Some(status(a.path))
        }
        _ => None,
    }
}

fn out(text: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

fn err(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

fn f(record: &serde_json::Value, key: &str) -> String {
    js::to_string(record.get(key))
}

fn purpose_suffix(record: &serde_json::Value, fmt: impl Fn(String) -> String) -> String {
    if js::truthy(record.get("purpose")) {
        fmt(f(record, "purpose"))
    } else {
        String::new()
    }
}

fn lock(path: &str, purpose: Option<&str>, persona: Option<&str>) -> i32 {
    let persona = persona
        .map(str::to_string)
        .or_else(|| js::env_trimmed("PHANTOMBOT_PERSONA"))
        .unwrap_or_else(|| "default".into());
    let conversation =
        js::env_trimmed("PHANTOMBOT_CONVERSATION").unwrap_or_else(|| "(unknown)".into());
    let turn_id = js::env_trimmed("PHANTOMBOT_TURN_ID");
    let claim = wl::Claim {
        workspace: path,
        persona: &persona,
        conversation: &conversation,
        turn_id: turn_id.as_deref(),
        purpose,
    };
    match wl::acquire(&claim) {
        wl::Acquire::Contended => {
            err(&format!(
                "another turn is claiming {path} right now — retry once, then use a different directory\n"
            ));
            1
        }
        wl::Acquire::Held(by) => {
            err(&format!(
                "workspace {} is held by {} since {}{}\nUse a different directory — do not wait, and do not write here.\n",
                f(&by, "workspace"),
                f(&by, "conversation"),
                f(&by, "acquired_at"),
                purpose_suffix(&by, |p| format!(" ({p})")),
            ));
            1
        }
        wl::Acquire::Unrecorded { record, disabled } => {
            err(&format!(
                "{}: {} is NOT claimed and no other turn can see it.\nProceeding WITHOUT protection — check for other turns before you write here.\n",
                if disabled {
                    "workspace locking is switched off (PHANTOMBOT_WORKSPACE_LOCKS)"
                } else {
                    "could not record the claim — the lock directory is unwritable"
                },
                f(&record, "workspace"),
            ));
            0
        }
        wl::Acquire::Recorded { record, took_over } => {
            let ws = f(&record, "workspace");
            if took_over {
                out(&format!(
                    "took over {ws} from a dead holder — check the tree is clean\n"
                ));
            }
            out(&format!("locked {ws}\n"));
            0
        }
    }
}

fn unlock(path: &str, force: bool) -> i32 {
    let turn_id = js::env_trimmed("PHANTOMBOT_TURN_ID");
    match wl::release(path, turn_id.as_deref(), force) {
        wl::Release::Ok => {
            out(&format!("unlocked {path}\n"));
            0
        }
        wl::Release::Contended => {
            err(&format!(
                "another turn is claiming or releasing {path} right now — retry once\n"
            ));
            1
        }
        wl::Release::Failed => {
            err(&format!(
                "could not remove the lock for {path} — the lock directory is unwritable; the claim expires on its own when the holding turn ends\n"
            ));
            1
        }
        wl::Release::NotOwner(by) => {
            err(&format!(
                "refusing to unlock {path}: it is held by {} since {} (use --force to override)\n",
                f(&by, "conversation"),
                f(&by, "acquired_at"),
            ));
            1
        }
    }
}

fn status(path: Option<&str>) -> i32 {
    if let Some(path) = path {
        match wl::holder(path) {
            None => out(&format!("{path} is not locked\n")),
            Some(h) => out(&format!(
                "{} held by {} since {}{}\n",
                f(&h, "workspace"),
                f(&h, "conversation"),
                f(&h, "acquired_at"),
                purpose_suffix(&h, |p| format!(" ({p})")),
            )),
        }
        return 0;
    }
    let locks = wl::list();
    if locks.is_empty() {
        out("no workspaces locked\n");
        return 0;
    }
    let mut text = String::new();
    for l in &locks {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}{}\n",
            f(l, "workspace"),
            f(l, "persona"),
            f(l, "conversation"),
            f(l, "acquired_at"),
            purpose_suffix(l, |p| format!("\t{p}")),
        ));
    }
    out(&text);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plain_forms_are_native() {
        let args = a(&["/w", "--purpose", "fix", "--persona=kai"]);
        let p = parse(&args, &["purpose", "persona"], &[]).unwrap();
        assert_eq!(p.path, Some("/w"));
        assert_eq!(p.value("purpose"), Some("fix"));
        assert_eq!(p.value("persona"), Some("kai"));
        let args = a(&["--force", "/w"]);
        assert!(parse(&args, &[], &["force"]).unwrap().has("force"));
    }

    #[test]
    fn everything_else_goes_to_the_engine() {
        for args in [
            vec!["/w", "--help"],
            vec!["/w", "/x"],
            vec!["--", "/w"],
            vec!["/w", "--purpose"],
            vec!["/w", "--purpose", "--persona"],
            vec!["/w", "--purpose="],
            vec!["/w", "--purpose", "a", "--purpose", "b"],
            vec!["/w", "--purpose", "007"],
            vec!["007"],
            vec!["/w", "--force=true"],
            vec!["/w", "-f"],
            vec![""],
        ] {
            assert!(
                parse(&a(&args), &["purpose", "persona"], &["force"]).is_none(),
                "{args:?}"
            );
        }
        assert!(run(&a(&["lock"])).is_none(), "missing path");
        assert!(run(&a(&["--help"])).is_none());
        assert!(run(&a(&["nope", "/w"])).is_none());
        assert!(run(&a(&[])).is_none());
    }
}

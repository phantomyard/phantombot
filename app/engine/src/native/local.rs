//! One tool on this PC, with no model and no turn: the desktop app's Local
//! tools (`piToolRunner` in `app/host/host.ts`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use super::files::{self, Dirs};
use super::search::{self, Grep};
use super::shell::{self, ShellContext};
use super::tools::{number_arg, text_arg, Call};
use crate::engine::dispatch::{ToolRun, ToolRunner};
use crate::turn::harness::AbortSignal;

/// Relative paths and commands start in `home`.
pub fn tool_runner(home: PathBuf) -> ToolRunner {
    // Two calls may change the same file.
    let writing = Mutex::new(());
    Arc::new(move |tool, args, abort| run(&home, &writing, tool, args, abort))
}

fn run(
    home: &std::path::Path,
    writing: &Mutex<()>,
    tool: &str,
    args: &Map<String, Value>,
    abort: &AbortSignal,
) -> Result<ToolRun, String> {
    if abort.is_aborted() {
        return Err("Operation aborted".into());
    }
    let call = Call {
        id: String::new(),
        name: tool.to_owned(),
        args: Value::Object(args.clone()),
    };
    let text = |key: &str| text_arg(&call, key);
    let number = |key: &str| number_arg(&call, key);
    let optional = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(key).map(Some),
    };
    let on = |key: &str| crate::js::truthy(args.get(key));
    let one = || writing.lock().unwrap_or_else(|e| e.into_inner());
    let dirs = Dirs {
        cwd: home,
        home: Some(home),
    };
    let out = match tool {
        "bash" => {
            let env: BTreeMap<String, String> = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect();
            let ctx = ShellContext {
                cwd: home,
                env: &env,
                temp_dir: &std::env::temp_dir(),
                abort,
            };
            let done = shell::finish(&ctx, &text("command")?, number("timeout")?, &mut || {})?;
            return Ok(ToolRun {
                is_error: done.code != 0,
                exit: Some(done.code.into()),
                truncated: done.truncated,
                output: done.text,
            });
        }
        "read" => files::read(dirs, &text("path")?, number("offset")?, number("limit")?)?,
        "write" => {
            let (path, content) = (text("path")?, text("content")?);
            let _one = one();
            files::write(dirs, &path, &content)?
        }
        "edit" => {
            let path = text("path")?;
            let _one = one();
            files::edit(dirs, &path, &call.args)?
        }
        "ls" => search::ls(dirs, optional("path")?.as_deref(), number("limit")?)?,
        "find" => search::find(
            dirs,
            &text("pattern")?,
            optional("path")?.as_deref(),
            number("limit")?,
            abort,
        )?,
        "grep" => search::grep(
            dirs,
            Grep {
                pattern: &text("pattern")?,
                path: optional("path")?.as_deref(),
                glob: optional("glob")?.as_deref(),
                ignore_case: on("ignoreCase"),
                literal: on("literal"),
                context: number("context")?,
                limit: number("limit")?,
            },
            abort,
        )?,
        _ => return Err(format!("Tool {tool} not found")),
    };
    Ok(ToolRun {
        output: out.text,
        truncated: out.truncated,
        ..ToolRun::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(home: &std::path::Path, tool: &str, args: Value) -> Result<ToolRun, String> {
        let args = args.as_object().unwrap().clone();
        tool_runner(home.to_owned())(tool, &args, &AbortSignal::new())
    }

    #[test]
    fn the_file_tools_work_from_the_home_directory() {
        let home = tempfile::tempdir().unwrap();
        let ok = |tool, args| {
            let done = call(home.path(), tool, args).unwrap();
            assert!(!done.is_error && !done.truncated && done.exit.is_none());
            done.output
        };
        let body = "one\ntwo\n";
        ok("write", json!({"path": "d/f.txt", "content": body}));
        ok(
            "edit",
            json!({"path": "~/d/f.txt", "edits": [{"oldText": "two", "newText": "2"}]}),
        );
        assert_eq!(ok("read", json!({"path": "d/f.txt"})), "one\n2\n");
        assert_eq!(ok("ls", json!({})), "d/");
        assert_eq!(ok("find", json!({"pattern": "*.txt"})), "d/f.txt");
        assert_eq!(
            ok(
                "grep",
                json!({"pattern": "ONE", "path": "d", "ignoreCase": true})
            ),
            "f.txt:1: one"
        );
        for (tool, args) in [
            ("read", json!({"path": "none"})),
            ("find", json!({})),
            ("ls", json!({"path": 7})),
            ("rm", json!({})),
        ] {
            assert!(call(home.path(), tool, args).is_err(), "{tool}");
        }
        ok(
            "write",
            json!({"path": "long", "content": "x\n".repeat(3000)}),
        );
        assert!(
            call(home.path(), "read", json!({"path": "long"}))
                .unwrap()
                .truncated
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_reports_its_exit_code() {
        let home = tempfile::tempdir().unwrap();
        let sh = |command| call(home.path(), "bash", json!({"command": command}));
        let done = sh("echo hi").unwrap();
        assert_eq!((done.output.as_str(), done.exit), ("hi\n", Some(0)));
        let done = sh("echo no; exit 3").unwrap();
        assert!(done.is_error);
        assert_eq!(done.exit, Some(3));
        assert_eq!(done.output, "no\n\n\nCommand exited with code 3");
        assert!(sh("seq 3000").unwrap().truncated);
        let late = json!({"command": "sleep 20", "timeout": 0.2});
        assert!(call(home.path(), "bash", late)
            .unwrap_err()
            .starts_with("Command timed out"));
    }

    /// Opening one would wait for a writer that never comes.
    #[cfg(unix)]
    #[test]
    fn a_pipe_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(home.path().join("p"))
            .status();
        assert!(made.unwrap().success());
        for (tool, args) in [
            ("read", json!({"path": "p"})),
            ("write", json!({"path": "p", "content": "x"})),
            ("edit", json!({"path": "p", "oldText": "a", "newText": "b"})),
            ("grep", json!({"path": "p", "pattern": "a"})),
        ] {
            let refused = call(home.path(), tool, args).unwrap_err();
            assert!(refused.starts_with("Not a regular file: "), "{refused}");
        }
    }
}

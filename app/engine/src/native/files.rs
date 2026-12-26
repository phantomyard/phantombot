//! The `read`, `write` and `edit` tools (pi `core/tools/{read,write,edit}.ts`).

use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::Value;

use super::edit::{self, Edit};
use super::image::{self, InlineImage};
use super::paths::{resolve_read_path, resolve_to_cwd};
use super::truncate::{
    format_size, truncate_head, TruncatedBy, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

/// What a tool call gives the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub image: Option<InlineImage>,
    /// The caps cut the text short.
    pub truncated: bool,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        ToolOutput {
            text,
            image: None,
            truncated: false,
        }
    }
}

/// Where relative and `~` paths point.
#[derive(Debug, Clone, Copy)]
pub struct Dirs<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
}

/// Node's wording for the errors a model meets, so it reads the same advice.
fn fs_error(e: &std::io::Error, call: &str, path: &Path) -> String {
    use std::io::ErrorKind::*;
    let what = match e.kind() {
        NotFound => "ENOENT: no such file or directory",
        PermissionDenied => "EACCES: permission denied",
        IsADirectory => "EISDIR: illegal operation on a directory",
        NotADirectory => "ENOTDIR: not a directory",
        _ => return format!("{e}, {call} '{}'", path.display()),
    };
    format!("{what}, {call} '{}'", path.display())
}

/// Opening a pipe or a device can wait for ever, and nothing could stop it.
pub(super) fn refuse_special(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() && !meta.is_dir() => {
            Err(format!("Not a regular file: {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The lines a read selected, and how many the file has.
struct Selection {
    lines: Vec<String>,
    file_lines: usize,
    /// Size of the first selected line, stored or not.
    first_bytes: usize,
}

/// Select lines `[start, end)` without holding the rest of the file: only what
/// [`truncate_head`] could show is stored.
fn select_lines(from: impl Read, start: usize, end: usize) -> std::io::Result<Selection> {
    let mut from = BufReader::with_capacity(64 * 1024, from);
    let mut lines: Vec<String> = Vec::new();
    let (mut line, mut stored, mut first_bytes) = (0, 0, 0);
    let mut bytes: Vec<u8> = Vec::new();
    let mut size = 0;
    let mut past_caps = false;
    let mut finish = |line: usize, bytes: &mut Vec<u8>, size: &mut usize| {
        if (start..end).contains(&line) {
            if line == start {
                first_bytes = *size;
            }
            // One line past the caps: truncation ignores a trailing empty line,
            // so the line after it must be there to show there is more.
            if !past_caps {
                past_caps = lines.len() > DEFAULT_MAX_LINES || stored > DEFAULT_MAX_BYTES;
                let text = String::from_utf8_lossy(bytes).into_owned();
                stored += text.len() + usize::from(!lines.is_empty());
                lines.push(text);
            }
        }
        bytes.clear();
        *size = 0;
    };
    loop {
        let buf = std::io::BufRead::fill_buf(&mut from)?;
        if buf.is_empty() {
            break;
        }
        let n = buf.len();
        for part in buf.split_inclusive(|b| *b == b'\n') {
            let (text, ended) = match part.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (part, false),
            };
            // An over-long line is measured, never stored whole.
            if (start..end).contains(&line) && size <= DEFAULT_MAX_BYTES {
                bytes.extend_from_slice(text);
            }
            size += text.len();
            if ended {
                finish(line, &mut bytes, &mut size);
                line += 1;
            }
        }
        std::io::BufRead::consume(&mut from, n);
    }
    finish(line, &mut bytes, &mut size);
    Ok(Selection {
        lines,
        file_lines: line + 1,
        first_bytes,
    })
}

/// `read`.
pub fn read(
    dirs: Dirs<'_>,
    path: &str,
    offset: Option<f64>,
    limit: Option<f64>,
) -> Result<ToolOutput, String> {
    let full = resolve_read_path(path, dirs.cwd, dirs.home);
    refuse_special(&full)?;
    let open = || std::fs::File::open(&full).map_err(|e| fs_error(&e, "access", &full));
    let mut head = Vec::new();
    open()?
        .take(image::SNIFF_BYTES as u64)
        .read_to_end(&mut head)
        .map_err(|e| fs_error(&e, "read", &full))?;
    if let Some(mime) = image::sniff(&head) {
        let bytes = std::fs::read(&full).map_err(|e| fs_error(&e, "open", &full))?;
        return Ok(match image::process(&bytes, mime) {
            Err(why) => format!("Read image file [{mime}]\n{why}").into(),
            Ok(img) => {
                let mut text = vec![format!("Read image file [{}]", img.mime)];
                text.extend(img.hints.iter().cloned());
                ToolOutput {
                    text: text.join("\n"),
                    image: Some(img),
                    truncated: false,
                }
            }
        });
    }

    // Offsets are 1-based; 0 and negatives mean the start.
    let start = offset.map_or(0, |o| (o as usize).saturating_sub(1));
    let count = limit.map(|l| l.max(0.0) as usize);
    let end = count.map_or(usize::MAX, |n| start.saturating_add(n));
    let got = select_lines(open()?, start, end).map_err(|e| fs_error(&e, "read", &full))?;
    let total = got.file_lines;
    if start >= total {
        return Err(format!(
            "Offset {} is beyond end of file ({total} lines total)",
            offset.unwrap_or_default()
        ));
    }
    let t = truncate_head(&got.lines.join("\n"));
    let first = start + 1;
    if got.first_bytes > DEFAULT_MAX_BYTES {
        let text = format!(
            "[Line {first} is {}, exceeds {} limit. Use bash: sed -n '{first}p' {path} | head -c {DEFAULT_MAX_BYTES}]",
            format_size(got.first_bytes),
            format_size(DEFAULT_MAX_BYTES)
        );
        return Ok(ToolOutput {
            text,
            image: None,
            truncated: true,
        });
    }
    let truncated = t.by.is_some();
    let mut text = t.content;
    if let Some(by) = t.by {
        let last = start + t.output_lines;
        let limit = match by {
            TruncatedBy::Lines => String::new(),
            TruncatedBy::Bytes => format!(" ({} limit)", format_size(DEFAULT_MAX_BYTES)),
        };
        text += &format!(
            "\n\n[Showing lines {first}-{last} of {total}{limit}. Use offset={} to continue.]",
            last + 1
        );
    } else if end < total {
        text += &format!(
            "\n\n[{} more lines in file. Use offset={} to continue.]",
            total - end,
            end + 1
        );
    }
    Ok(ToolOutput {
        text,
        image: None,
        truncated,
    })
}

/// `write`.
pub fn write(dirs: Dirs<'_>, path: &str, content: &str) -> Result<ToolOutput, String> {
    let full = resolve_to_cwd(path, dirs.cwd, dirs.home);
    refuse_special(&full)?;
    if let Some(dir) = full.parent() {
        std::fs::create_dir_all(dir).map_err(|e| fs_error(&e, "mkdir", dir))?;
    }
    std::fs::write(&full, content).map_err(|e| fs_error(&e, "open", &full))?;
    Ok(format!("Successfully wrote to {path}").into())
}

/// `prepareEditArguments`: the shapes models send instead of an `edits` array
/// (a JSON string, one bare object, or top-level `oldText`/`newText`).
fn edits_of(args: &Value) -> Vec<Edit> {
    let one = |v: &Value| serde_json::from_value::<Edit>(v.clone()).ok();
    let many = |v: &Value| match v {
        Value::Array(_) => serde_json::from_value(v.clone()).unwrap_or_default(),
        v => one(v).into_iter().collect::<Vec<Edit>>(),
    };
    let mut edits = match args.get("edits") {
        Some(Value::String(s)) => serde_json::from_str(s).map_or(Vec::new(), |v| many(&v)),
        Some(v) => many(v),
        None => Vec::new(),
    };
    edits.extend(one(args));
    edits
}

/// `edit`.
pub fn edit(dirs: Dirs<'_>, path: &str, args: &Value) -> Result<ToolOutput, String> {
    let edits = edits_of(args);
    if edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    }
    let full = resolve_to_cwd(path, dirs.cwd, dirs.home);
    refuse_special(&full)?;
    let refused = |e: std::io::Error| {
        let text = fs_error(&e, "open", &full);
        let code = text.split(':').next().unwrap_or(&text).to_string();
        format!("Could not edit file: {path}. Error code: {code}.")
    };
    // Opened for writing first, so a read-only file is refused before matching.
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&full)
        .map_err(refused)?;
    let raw = std::fs::read(&full).map_err(refused)?;
    let new = edit::apply(&String::from_utf8_lossy(&raw), &edits, path)?;
    std::fs::write(&full, new).map_err(refused)?;
    Ok(format!("Successfully replaced {} block(s) in {path}.", edits.len()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dirs(d: &tempfile::TempDir) -> Dirs<'_> {
        Dirs {
            cwd: d.path(),
            home: None,
        }
    }

    #[test]
    fn write_read_edit_round_trip() {
        let d = tempfile::tempdir().unwrap();
        write(dirs(&d), "a/b/f.txt", "one\ntwo\nthree\n").unwrap();
        let text = |o, l| read(dirs(&d), "a/b/f.txt", o, l).unwrap().text;
        assert_eq!(text(None, None), "one\ntwo\nthree\n");
        assert_eq!(
            text(Some(2.0), Some(1.0)),
            "two\n\n[2 more lines in file. Use offset=3 to continue.]"
        );
        let e = json!({"edits": [{"oldText": "two", "newText": "2"}]});
        assert_eq!(
            edit(dirs(&d), "a/b/f.txt", &e).unwrap().text,
            "Successfully replaced 1 block(s) in a/b/f.txt."
        );
        assert_eq!(text(None, None), "one\n2\nthree\n");
        assert_eq!(
            read(dirs(&d), "a/b/f.txt", Some(9.0), None).unwrap_err(),
            "Offset 9 is beyond end of file (4 lines total)"
        );
    }

    #[test]
    fn long_files_say_how_to_go_on() {
        let d = tempfile::tempdir().unwrap();
        let body: Vec<String> = (1..=2500).map(|i| format!("l{i}")).collect();
        write(dirs(&d), "f", &body.join("\n")).unwrap();
        let got = read(dirs(&d), "f", None, None).unwrap().text;
        assert!(
            got.ends_with("l2000\n\n[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]")
        );
        write(dirs(&d), "g", &vec!["y".repeat(1000); 100].join("\n")).unwrap();
        let got = read(dirs(&d), "g", None, None).unwrap().text;
        assert!(
            got.ends_with("[Showing lines 1-51 of 100 (50.0KB limit). Use offset=52 to continue.]")
        );
        // The line at the cap is empty, and there is still more after it.
        write(
            dirs(&d),
            "e",
            &format!("{}\n\nz", vec!["x"; 2000].join("\n")),
        )
        .unwrap();
        let got = read(dirs(&d), "e", None, None).unwrap().text;
        assert!(got.ends_with("[Showing lines 1-2000 of 2002. Use offset=2001 to continue.]"));
        write(dirs(&d), "h", &format!("a\n{}\nb", "z".repeat(200_000))).unwrap();
        let got = read(dirs(&d), "h", Some(2.0), None).unwrap().text;
        assert_eq!(
            got,
            "[Line 2 is 195.3KB, exceeds 50.0KB limit. Use bash: sed -n '2p' h | head -c 51200]"
        );
    }

    #[test]
    fn edits_in_every_shape_models_send() {
        let e = json!({"oldText": "a", "newText": "b"});
        for args in [
            json!({"edits": [e]}),
            json!({"edits": e}),
            json!({"edits": json!([e]).to_string()}),
            json!({"edits": e.to_string()}),
            e.clone(),
        ] {
            assert_eq!(edits_of(&args).len(), 1, "{args}");
        }
        assert!(edits_of(&json!({"edits": "nonsense"})).is_empty());
    }

    #[test]
    fn missing_files_read_like_node() {
        let d = tempfile::tempdir().unwrap();
        let e = read(dirs(&d), "no", None, None).unwrap_err();
        assert!(
            e.starts_with("ENOENT: no such file or directory, access '"),
            "{e}"
        );
        let args = json!({"oldText": "a", "newText": "b"});
        assert_eq!(
            edit(dirs(&d), "no", &args).unwrap_err(),
            "Could not edit file: no. Error code: ENOENT."
        );
    }
}

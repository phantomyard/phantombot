//! OpenClaw → phantombot persona importer (`src/importer/openclaw.ts`).
//!
//! Walks an OpenClaw agent directory and copies:
//!   - all top-level markdown files (recognised identity/memory files and any
//!     other free `.md` agent context);
//!   - `memory/` and `kb/` recursively, `.md` only.
//!
//! Skipped explicitly:
//!   - SQLite files (`*.sqlite`, `*.sqlite-*`, `*.db`) and `.jsonl`
//!     transcripts;
//!   - dotfiles (`.env`, `.git`, ...);
//!   - any other subdirectory (`node_modules`, `dist`, ...), and every
//!     directory that is not `memory/` or `kb/`.
//!
//! Error messages, skip annotations and `copied`/`skipped` entries (in
//! directory-listing order, with `relative()`-shaped paths) match the
//! TypeScript.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const RECOGNIZED_FILES: [&str; 6] = [
    "BOOT.md",
    "SOUL.md",
    "IDENTITY.md",
    "MEMORY.md",
    "tools.md",
    "AGENTS.md",
];

const IDENTITY_FILES: [&str; 3] = ["BOOT.md", "SOUL.md", "IDENTITY.md"];

const RECURSE_DIRS: [&str; 2] = ["memory", "kb"];

const SKIP_DIRS: [&str; 5] = ["node_modules", ".git", "dist", "build", "target"];

const SKIP_EXTENSIONS: [&str; 6] = [
    ".sqlite",
    ".sqlite-journal",
    ".sqlite-wal",
    ".sqlite-shm",
    ".db",
    ".jsonl",
];

/// `ImportPersonaInput`.
#[derive(Debug, Clone)]
pub struct ImportPersonaInput {
    /// Path to the OpenClaw (or phantombot-shaped) agent directory.
    pub source: PathBuf,
    /// Personas root directory (typically `config.personasDir`).
    pub personas_dir: PathBuf,
    /// Override target persona name. Defaults to `basename(source)`.
    pub as_name: Option<String>,
    /// Replace an existing persona of the same name.
    pub overwrite: bool,
}

/// `ImportPersonaResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPersonaResult {
    /// Final persona name.
    pub name: String,
    /// Directory the files were copied into.
    pub target_dir: PathBuf,
    /// Filenames copied, in source-listing order.
    pub copied: Vec<String>,
    /// Entries skipped (with a reason annotation).
    pub skipped: Vec<String>,
}

/// `importPersona`.
pub fn import_persona(input: &ImportPersonaInput) -> Result<ImportPersonaResult, String> {
    let src = &input.source;
    let src_display = src.display().to_string();
    let src_stat =
        fs::metadata(src).map_err(|_| format!("source path does not exist: {src_display}"))?;
    if !src_stat.is_dir() {
        return Err(format!("source path is not a directory: {src_display}"));
    }

    let entries = read_dir_entries(src).map_err(|e| e.to_string())?;

    let has_identity = entries
        .iter()
        .any(|e| e.kind == EntryKind::File && IDENTITY_FILES.contains(&e.name.as_str()));
    if !has_identity {
        return Err(format!(
            "no identity file in source (expected one of: {}): {src_display}",
            IDENTITY_FILES.join(", ")
        ));
    }

    let name = input.as_name.clone().unwrap_or_else(|| js_basename(src));
    if !valid_name(&name) {
        return Err(format!(
            "invalid persona name '{name}' — use letters, digits, '-', or '_'"
        ));
    }

    let target_dir = input.personas_dir.join(&name);
    if dir_exists(&target_dir) && !input.overwrite {
        return Err(format!(
            "persona '{name}' already exists at {} (use --overwrite to replace)",
            target_dir.display()
        ));
    }

    fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;

    let mut copied = Vec::new();
    let mut skipped = Vec::new();

    for e in &entries {
        match e.kind {
            EntryKind::Dir => {
                if RECURSE_DIRS.contains(&e.name.as_str()) {
                    copy_markdown_tree(
                        &src.join(&e.name),
                        &target_dir.join(&e.name),
                        &mut copied,
                        &mut skipped,
                        &target_dir,
                    )?;
                } else {
                    let reason = if SKIP_DIRS.contains(&e.name.as_str()) {
                        "(non-portable directory)"
                    } else {
                        "(phantombot only imports top-level files + memory/ + kb/)"
                    };
                    skipped.push(format!("{}/ {reason}", e.name));
                }
            }
            EntryKind::Other => {
                skipped.push(format!("{} (not a regular file)", e.name));
            }
            EntryKind::File => {
                if e.name.starts_with('.') {
                    skipped.push(format!("{} (dotfile)", e.name));
                    continue;
                }
                let ext = extname(&e.name).to_lowercase();
                if SKIP_EXTENSIONS.contains(&ext.as_str()) {
                    skipped.push(format!("{} (non-portable: {ext})", e.name));
                    continue;
                }
                if RECOGNIZED_FILES.contains(&e.name.as_str()) || ext == ".md" {
                    fs::copy(src.join(&e.name), target_dir.join(&e.name))
                        .map_err(|e| e.to_string())?;
                    copied.push(e.name.clone());
                } else {
                    skipped.push(format!("{} (not markdown)", e.name));
                }
            }
        }
    }

    Ok(ImportPersonaResult {
        name,
        target_dir,
        copied,
        skipped,
    })
}

/// Recursively copy `.md` files from `src` to `dst`, mirroring the directory
/// structure. Skips dotfiles, `SKIP_DIRS` and non-markdown files. Logs entries
/// in `copied` / `skipped` relative to the top of `base_dst`.
fn copy_markdown_tree(
    src: &Path,
    dst: &Path,
    copied: &mut Vec<String>,
    skipped: &mut Vec<String>,
    base_dst: &Path,
) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let entries = match read_dir_entries(src) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for e in &entries {
        let path = dst.join(&e.name);
        let rel = js_relative(base_dst, &path);
        if e.name.starts_with('.') {
            skipped.push(format!("{rel} (dotfile)"));
            continue;
        }
        match e.kind {
            EntryKind::Dir => {
                if SKIP_DIRS.contains(&e.name.as_str()) {
                    skipped.push(format!("{rel}/ (non-portable directory)"));
                } else {
                    copy_markdown_tree(&src.join(&e.name), &path, copied, skipped, base_dst)?;
                }
            }
            EntryKind::File => {
                let ext = extname(&e.name).to_lowercase();
                if SKIP_EXTENSIONS.contains(&ext.as_str()) {
                    skipped.push(format!("{rel} (non-portable: {ext})"));
                    continue;
                }
                if ext != ".md" {
                    skipped.push(format!("{rel} (not markdown)"));
                    continue;
                }
                fs::copy(src.join(&e.name), &path).map_err(|e| e.to_string())?;
                copied.push(rel);
            }
            EntryKind::Other => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    Other,
}

struct Entry {
    name: String,
    kind: EntryKind,
}

/// One `readdir(..., { withFileTypes: true })` listing, in the order the OS
/// returns it.
fn read_dir_entries(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = match entry.file_type()? {
            t if t.is_file() => EntryKind::File,
            t if t.is_dir() => EntryKind::Dir,
            _ => EntryKind::Other,
        };
        out.push(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
        });
    }
    Ok(out)
}

fn dir_exists(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Node `path.extname` on a bare filename: the suffix from the last `.` in the
/// final segment, unless the last `.` is the first character.
fn extname(name: &str) -> String {
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => name[i..].to_string(),
    }
}

/// Node `path.basename` for the host platform: the last non-empty segment of
/// `path` (POSIX splits on `/`; Windows splits on `/` and `\`, and a bare
/// drive root such as `C:` or `C:\` has basename `""`).
fn js_basename(path: &Path) -> String {
    js_basename_str(&path.to_string_lossy(), cfg!(windows))
}

fn is_sep(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

fn js_basename_str(path: &str, windows: bool) -> String {
    let trimmed = path.trim_end_matches(|c| is_sep(c, windows));
    if trimmed.is_empty() {
        return String::new();
    }
    let mut base = match trimmed.rfind(|c| is_sep(c, windows)) {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    };
    // win32: a drive prefix (`C:`) is not part of the basename, so a bare
    // device root (`C:`) has none and `C:foo` is `foo`.
    if windows {
        let b = base.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            base = &base[2..];
        }
    }
    base.to_string()
}

/// Node `path.relative(base, target)` for the host platform, over lexically
/// normalized absolute paths: `/`-joined on POSIX, `\`-joined on Windows
/// (where the root and each segment compare case-insensitively, and a
/// different root yields the target path itself). Used only for paths under
/// `base` in this module.
fn js_relative(base: &Path, target: &Path) -> String {
    js_relative_str(
        &base.to_string_lossy(),
        &target.to_string_lossy(),
        cfg!(windows),
    )
}

fn split_segments(s: &str) -> Vec<String> {
    s.split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_string)
        .collect()
}

/// `(root, segments)` the way `path.win32.parse` splits a path: the drive
/// letter (`C:`) or UNC share (`\\server\share`) is the root, and both `/`
/// and `\` separate segments.
fn split_win32(s: &str) -> (String, Vec<String>) {
    let b = s.as_bytes();
    let is_sep_b = |c: u8| c == b'/' || c == b'\\';
    if b.len() >= 2 && is_sep_b(b[0]) && is_sep_b(b[1]) {
        let rest = &s[2..];
        let mut parts = rest.splitn(3, ['/', '\\']);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        return (format!("\\\\{server}\\{share}"), split_win32_segments(tail));
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let rest = &s[2..];
        let tail = rest.trim_start_matches(['/', '\\']);
        return (s[..2].to_string(), split_win32_segments(tail));
    }
    (String::new(), split_win32_segments(s))
}

fn split_win32_segments(s: &str) -> Vec<String> {
    s.split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_string)
        .collect()
}

fn js_relative_str(base: &str, target: &str, windows: bool) -> String {
    if windows {
        let (base_root, base_segs) = split_win32(base);
        let (target_root, target_segs) = split_win32(target);
        if !base_root.eq_ignore_ascii_case(&target_root) {
            let mut parts = vec![target_root];
            parts.extend(target_segs);
            return parts.join("\\");
        }
        let mut common = 0;
        while common < base_segs.len()
            && common < target_segs.len()
            && base_segs[common].eq_ignore_ascii_case(&target_segs[common])
        {
            common += 1;
        }
        let mut parts: Vec<String> = Vec::new();
        for _ in common..base_segs.len() {
            parts.push("..".to_string());
        }
        parts.extend(target_segs[common..].iter().cloned());
        return parts.join("\\");
    }
    let base_segs = split_segments(base);
    let target_segs = split_segments(target);
    let mut common = 0;
    while common < base_segs.len()
        && common < target_segs.len()
        && base_segs[common] == target_segs[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_segs.len() {
        parts.push("..".to_string());
    }
    parts.extend(target_segs[common..].iter().cloned());
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().to_path_buf();
        let source = work.join("openclaw-agent");
        let personas = work.join("personas");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&personas).unwrap();
        (t, source, personas)
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    /// `path.relative` output shape on the host platform.
    fn rel(parts: &[&str]) -> String {
        parts.join(std::path::MAIN_SEPARATOR_STR)
    }

    #[test]
    fn basename_and_relative_match_node_path_on_both_platforms() {
        // path.win32 ground truth from node:path.
        for (input, want) in [
            ("C:\\Users\\me\\openclaw", "openclaw"),
            ("C:\\Users\\me\\openclaw\\", "openclaw"),
            ("C:\\", ""),
            ("C:", ""),
            ("C:foo", "foo"),
            ("C:/Users/me/openclaw", "openclaw"),
            ("\\\\server\\share\\dir", "dir"),
            ("openclaw", "openclaw"),
            ("", ""),
        ] {
            assert_eq!(js_basename_str(input, true), want, "win32 basename {input}");
        }
        for (input, want) in [
            ("/home/me/openclaw", "openclaw"),
            ("/home/me/openclaw/", "openclaw"),
            ("/", ""),
            ("", ""),
            ("openclaw", "openclaw"),
        ] {
            assert_eq!(
                js_basename_str(input, false),
                want,
                "posix basename {input}"
            );
        }
        for (a, b, want) in [
            (
                "C:\\a\\b",
                "C:\\a\\b\\memory\\decisions.md",
                "memory\\decisions.md",
            ),
            ("C:/a/b", "C:\\a\\b\\memory\\x.md", "memory\\x.md"),
            ("C:\\a\\b", "c:\\a\\b\\x.md", "x.md"),
            ("C:\\a\\b", "C:\\a\\b", ""),
            ("C:\\a\\b\\", "C:\\a\\b\\kb\\n.md", "kb\\n.md"),
            ("C:\\a\\b\\c", "C:\\a\\b", ".."),
            ("C:\\a\\b", "C:\\a\\bc\\d.md", "..\\bc\\d.md"),
            ("\\\\srv\\sh\\a", "\\\\SRV\\SH\\a\\x.md", "x.md"),
            ("D:\\a", "C:\\b", "C:\\b"),
        ] {
            assert_eq!(
                js_relative_str(a, b, true),
                want,
                "win32 relative {a} -> {b}"
            );
        }
        for (a, b, want) in [
            ("/a/b", "/a/b/memory/decisions.md", "memory/decisions.md"),
            ("/a/b", "/a/b", ""),
            ("/a/b/", "/a/b/kb/n.md", "kb/n.md"),
            ("/a/b/c", "/a/b", ".."),
            ("/a/b", "/a/bc/d.md", "../bc/d.md"),
        ] {
            assert_eq!(
                js_relative_str(a, b, false),
                want,
                "posix relative {a} -> {b}"
            );
        }
    }

    #[test]
    fn extname_matches_node() {
        for (input, want) in [
            ("a.md", ".md"),
            ("a.", "."),
            ("..a", ".a"),
            (".a", ""),
            ("a..b", ".b"),
            ("a.b", ".b"),
            ("...", "."),
            ("foo", ""),
            ("a.MD", ".MD"),
            ("a.sqlite-journal", ".sqlite-journal"),
        ] {
            assert_eq!(extname(input), want, "{input}");
        }
    }

    #[test]
    fn copies_recognized_and_bonus_markdown_files() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "id");
        write(&source.join("MEMORY.md"), "mem");
        write(&source.join("tools.md"), "tools");
        write(&source.join("playbook.md"), "extra");
        write(&source.join("notes.md"), "more");

        let r = import_persona(&ImportPersonaInput {
            source: source.clone(),
            personas_dir: personas.clone(),
            as_name: Some("robbie".into()),
            overwrite: false,
        })
        .unwrap();

        assert_eq!(r.name, "robbie");
        assert_eq!(r.target_dir, personas.join("robbie"));
        let mut copied = r.copied.clone();
        copied.sort();
        assert_eq!(
            copied,
            [
                "BOOT.md",
                "MEMORY.md",
                "notes.md",
                "playbook.md",
                "tools.md"
            ]
        );
        assert!(r.skipped.is_empty());
        assert_eq!(
            fs::read_to_string(r.target_dir.join("BOOT.md")).unwrap(),
            "id"
        );
    }

    #[test]
    fn derives_name_from_source_basename() {
        let (_t, source, personas) = setup();
        let dir = source.parent().unwrap().join("robbie");
        write(&dir.join("BOOT.md"), "id");
        let r = import_persona(&ImportPersonaInput {
            source: dir,
            personas_dir: personas,
            as_name: None,
            overwrite: false,
        })
        .unwrap();
        assert_eq!(r.name, "robbie");
    }

    #[test]
    fn skips_dotfiles_sqlite_jsonl_and_non_markdown() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "id");
        write(&source.join(".env"), "secret=1");
        write(&source.join("memory.sqlite"), "binary");
        write(&source.join("memory.sqlite-journal"), "binary");
        write(&source.join("history.jsonl"), "{}");
        write(&source.join("config.toml"), "key=val");
        write(&source.join("script.sh"), "#!/bin/bash");

        let r = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas,
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap();

        assert_eq!(r.copied, ["BOOT.md"]);
        assert!(r.skipped.iter().any(|s| s == ".env (dotfile)"));
        assert!(r
            .skipped
            .iter()
            .any(|s| s == "memory.sqlite (non-portable: .sqlite)"));
        assert!(r
            .skipped
            .iter()
            .any(|s| s == "memory.sqlite-journal (non-portable: .sqlite-journal)"));
        assert!(r
            .skipped
            .iter()
            .any(|s| s == "history.jsonl (non-portable: .jsonl)"));
        assert!(r.skipped.iter().any(|s| s == "config.toml (not markdown)"));
        assert!(r.skipped.iter().any(|s| s == "script.sh (not markdown)"));
    }

    #[test]
    fn skips_top_level_subdirs_outside_memory_and_kb() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "id");
        fs::create_dir_all(source.join("node_modules")).unwrap();
        fs::create_dir_all(source.join(".git")).unwrap();
        fs::create_dir_all(source.join("subdir")).unwrap();

        let r = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas,
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap();

        assert_eq!(r.copied, ["BOOT.md"]);
        assert!(r
            .skipped
            .iter()
            .any(|s| s == "node_modules/ (non-portable directory)"));
        assert!(r
            .skipped
            .iter()
            .any(|s| s == ".git/ (non-portable directory)"));
        assert!(r
            .skipped
            .iter()
            .any(|s| { s == "subdir/ (phantombot only imports top-level files + memory/ + kb/)" }));
    }

    #[test]
    fn copies_md_recursively_from_memory_and_kb() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "id");
        write(&source.join("memory/decisions.md"), "we chose X");
        write(&source.join("memory/2026-05-02.md"), "today");
        write(&source.join("kb/concepts/DeyeInverter.md"), "deye specs");
        write(&source.join("kb/Home.md"), "# Home");

        let r = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas.clone(),
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap();

        assert!(r.copied.contains(&"BOOT.md".to_string()));
        assert!(r.copied.contains(&rel(&["memory", "decisions.md"])));
        assert!(r.copied.contains(&rel(&["memory", "2026-05-02.md"])));
        assert!(r.copied.contains(&rel(&["kb", "Home.md"])));
        assert!(r
            .copied
            .contains(&rel(&["kb", "concepts", "DeyeInverter.md"])));
        let dec = fs::read_to_string(personas.join("x/memory/decisions.md")).unwrap();
        assert_eq!(dec, "we chose X");
        let inv = fs::read_to_string(personas.join("x/kb/concepts/DeyeInverter.md")).unwrap();
        assert_eq!(inv, "deye specs");
    }

    #[test]
    fn skips_non_md_and_dotfiles_inside_memory_and_kb() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "id");
        write(&source.join("kb/data.json"), "{}");
        write(&source.join("kb/.secret"), "shh");
        write(&source.join("kb/Note.md"), "note");

        let r = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas,
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap();

        assert!(r.copied.contains(&rel(&["kb", "Note.md"])));
        assert!(!r.copied.iter().any(|c| c.contains("data.json")));
        assert!(!r.copied.iter().any(|c| c.contains(".secret")));
        assert!(r
            .skipped
            .iter()
            .any(|s| *s == format!("{} (not markdown)", rel(&["kb", "data.json"]))));
        assert!(r
            .skipped
            .iter()
            .any(|s| *s == format!("{} (dotfile)", rel(&["kb", ".secret"]))));
    }

    #[test]
    fn error_paths_match_typescript() {
        let (_t, source, personas) = setup();

        let missing = import_persona(&ImportPersonaInput {
            source: source.join("nope"),
            personas_dir: personas.clone(),
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap_err();
        assert!(missing.contains("source path does not exist"));

        let file = source.parent().unwrap().join("afile.md");
        write(&file, "");
        let not_dir = import_persona(&ImportPersonaInput {
            source: file,
            personas_dir: personas.clone(),
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap_err();
        assert!(not_dir.contains("not a directory"));

        write(&source.join("MEMORY.md"), "just memory");
        let no_identity = import_persona(&ImportPersonaInput {
            source: source.clone(),
            personas_dir: personas.clone(),
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap_err();
        assert!(no_identity.contains("no identity file"));

        write(&source.join("BOOT.md"), "id");
        let bad_name = import_persona(&ImportPersonaInput {
            source: source.clone(),
            personas_dir: personas.clone(),
            as_name: Some("has spaces".into()),
            overwrite: false,
        })
        .unwrap_err();
        assert!(bad_name.contains("invalid persona name"));

        fs::create_dir_all(personas.join("x")).unwrap();
        let exists = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas,
            as_name: Some("x".into()),
            overwrite: false,
        })
        .unwrap_err();
        assert!(exists.contains("already exists"));
    }

    #[test]
    fn overwrite_replaces_existing_persona_file() {
        let (_t, source, personas) = setup();
        write(&source.join("BOOT.md"), "new id");
        write(&personas.join("x/BOOT.md"), "old id");
        let r = import_persona(&ImportPersonaInput {
            source,
            personas_dir: personas.clone(),
            as_name: Some("x".into()),
            overwrite: true,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(r.target_dir.join("BOOT.md")).unwrap(),
            "new id"
        );
    }
}

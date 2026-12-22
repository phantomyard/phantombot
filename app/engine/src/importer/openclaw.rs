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
//! directory-listing order, with `/`-joined relative paths) match the
//! TypeScript.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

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

/// Node `path.basename` (POSIX): the last non-empty segment of `path`.
fn js_basename(path: &Path) -> String {
    let s = path.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rsplit('/').next() {
        Some(part) => part.to_string(),
        None => trimmed.to_string(),
    }
}

/// Node `path.relative(base, target)` with `/` separators, over lexically
/// normalized absolute paths. Used only for paths under `base` in this module.
fn js_relative(base: &Path, target: &Path) -> String {
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let target_parts: Vec<Component<'_>> = target.components().collect();
    let mut common = 0;
    while common < base_parts.len()
        && common < target_parts.len()
        && base_parts[common] == target_parts[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_string());
    }
    for c in &target_parts[common..] {
        if let Some(s) = c.as_os_str().to_str() {
            parts.push(s.to_string());
        }
    }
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
        assert!(r.copied.contains(&"memory/decisions.md".to_string()));
        assert!(r.copied.contains(&"memory/2026-05-02.md".to_string()));
        assert!(r.copied.contains(&"kb/Home.md".to_string()));
        assert!(r
            .copied
            .contains(&"kb/concepts/DeyeInverter.md".to_string()));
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

        assert!(r.copied.contains(&"kb/Note.md".to_string()));
        assert!(!r.copied.iter().any(|c| c.contains("data.json")));
        assert!(!r.copied.iter().any(|c| c.contains(".secret")));
        assert!(r.skipped.iter().any(|s| s == "kb/data.json (not markdown)"));
        assert!(r.skipped.iter().any(|s| s == "kb/.secret (dotfile)"));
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

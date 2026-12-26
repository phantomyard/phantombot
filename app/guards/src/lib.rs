//! Helpers shared by the repo guards in `tests/`.

use std::path::{Path, PathBuf};

/// The repository root: two levels above `app/guards`.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root exists")
}

/// Read a repo-relative file as UTF-8.
pub fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Read a repo-relative file as bytes (for the install.ps1 BOM check).
pub fn read_bytes(rel: &str) -> Vec<u8> {
    let path = repo_root().join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Repo-relative paths (forward slashes) of every `*.md` under `dir`.
pub fn markdown_files(dir: &str) -> Vec<String> {
    fn walk(root: &Path, rel: &str, out: &mut Vec<String>) {
        let here = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let mut entries: Vec<_> = std::fs::read_dir(&here)
            .unwrap_or_else(|e| panic!("read_dir {}: {e}", here.display()))
            .map(|e| e.expect("dir entry").file_name())
            .collect();
        entries.sort();
        for name in entries {
            let name = name.to_string_lossy().to_string();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let path = here.join(&name);
            if path.is_dir() {
                walk(root, &child_rel, out);
            } else if name.ends_with(".md") {
                out.push(child_rel);
            }
        }
    }
    let root = repo_root();
    let mut out = Vec::new();
    walk(&root, dir, &mut out);
    out.sort();
    out
}

/// `decodeURIComponent`: percent-decode a link target (`%20` -> ' ').
pub fn decode_uri_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Minimal glob (`*` inside one path segment, `{a,b}` alternatives) — enough
/// for the AGENTS.md path map's spans. A pattern that stops matching anything
/// fails the guard loudly instead of passing by accident.
pub fn glob_has_match(pattern: &str) -> bool {
    let root = repo_root();
    expand_braces(pattern).iter().any(|p| glob_one(&root, p))
}

fn expand_braces(pattern: &str) -> Vec<String> {
    if let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}')) {
        if close > open {
            let (head, tail) = (&pattern[..open], &pattern[close + 1..]);
            let inner = &pattern[open + 1..close];
            return inner
                .split(',')
                .map(|alt| format!("{head}{alt}{tail}"))
                .collect();
        }
    }
    vec![pattern.to_string()]
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ni < n.len() {
        if pi < p.len() && p[pi] == n[ni] {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ni;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_one(root: &Path, pattern: &str) -> bool {
    let pattern = pattern.trim_end_matches('/');
    if !pattern.contains('*') {
        return root.join(pattern).exists();
    }
    fn walk(dir: &Path, segments: &[&str]) -> bool {
        let Some((head, rest)) = segments.split_first() else {
            return true;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !wildcard_match(head, &name) {
                continue;
            }
            if rest.is_empty() {
                return true;
            }
            if entry.path().is_dir() && walk(&entry.path(), rest) {
                return true;
            }
        }
        false
    }
    let segments: Vec<&str> = pattern.split('/').collect();
    walk(root, &segments)
}

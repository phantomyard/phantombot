//! The public documentation contract — ported from
//! `tests/readme-contract.test.ts`.
//!
//! Every claim in the README and the public docs is checked against the
//! tree that makes it true: a documented command against the Rust command
//! surface (`root_help.rs`), a relative link against the file it names, the
//! security page against the Rust screener and config loader that implement
//! it, and the contributor invariants index against the invariant pages
//! themselves.

use phantomyard_guards::{decode_uri_component, glob_has_match, markdown_files, read, repo_root};
use regex::Regex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn load_pages() -> BTreeMap<String, String> {
    let mut paths: Vec<String> = vec![
        "README.md".to_string(),
        "AGENTS.md".to_string(),
        "CONTRIBUTING.md".to_string(),
        "SECURITY.md".to_string(),
    ];
    paths.extend(markdown_files("docs"));
    let root = repo_root();
    paths
        .into_iter()
        .map(|p| {
            let body =
                std::fs::read_to_string(root.join(&p)).unwrap_or_else(|e| panic!("read {p}: {e}"));
            (p, body)
        })
        .collect()
}

fn is_contributor_doc(path: &str) -> bool {
    Regex::new(r"^(?:AGENTS\.md|docs/contributing/(?:invariants/|repo-layout\.md))")
        .unwrap()
        .is_match(path)
}

/// The top-level command names the Rust root surface lists (HELP_GROUPS in
/// `app/engine/src/root_help.rs`) — the dispatcher's own table, read as text
/// so this guard crate stays dependency-free.
fn known_commands() -> Vec<String> {
    let src = read("app/engine/src/root_help.rs");
    let start = src
        .find("pub const HELP_GROUPS")
        .expect("HELP_GROUPS present");
    let end = src[start..]
        .find("pub const DESCRIPTIONS")
        .map(|i| start + i)
        .unwrap_or(src.len());
    let block = &src[start..end];
    let quoted = Regex::new(r#""([a-z][a-z0-9-]*)""#).unwrap();
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(i) = rest.find("commands: &[") {
        let after = &rest[i + "commands: &[".len()..];
        let close = after.find(']').expect("commands array closes");
        for cap in quoted.captures_iter(&after[..close]) {
            out.push(cap[1].to_string());
        }
        rest = &after[close..];
    }
    assert!(!out.is_empty(), "no commands found in HELP_GROUPS");
    out
}

#[test]
fn keeps_the_repository_front_door_human_sized() {
    let pages = load_pages();
    let readme = pages.get("README.md").cloned().unwrap_or_default();
    let prose = Regex::new(r"(?s)```.*?```")
        .unwrap()
        .replace_all(&readme, " ");
    let prose = Regex::new(r"<[^>]+>").unwrap().replace_all(&prose, " ");
    let words = prose.split_whitespace().count();
    assert!(words <= 700, "README.md is {words} words (limit 700)");
    assert!(readme.contains("docs/README.md"));
    assert!(readme.contains("phantombot --help"));
}

#[test]
fn every_documented_top_level_command_resolves_in_the_dispatcher() {
    let pages = load_pages();
    let public_docs: String = pages
        .iter()
        .filter(|(path, _)| !is_contributor_doc(path))
        .map(|(_, body)| body.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let fence = Regex::new(r"(?s)```([^\n]*)\n(.*?)```").unwrap();
    let fenced: Vec<String> = fence
        .captures_iter(&public_docs)
        // Diagram fences (mermaid) are illustrations, not CLI examples —
        // their node labels would otherwise be validated as commands.
        .filter(|m| !m[1].contains("mermaid"))
        .map(|m| m[2].to_string())
        .collect();
    let inline = Regex::new(r"`(phantombot [^`]+)`").unwrap();
    let inline_examples: Vec<String> = inline
        .captures_iter(&public_docs)
        .map(|m| m[1].to_string())
        .collect();
    let examples = format!("{}\n{}", fenced.join("\n"), inline_examples.join("\n"));
    let token = Regex::new(r"\bphantombot ([^\s`]+)").unwrap();
    let allowed = Regex::new(r"^[a-z][a-z-]*(?:\|[a-z][a-z-]*)*$").unwrap();
    let documented: Vec<String> = token
        .captures_iter(&examples)
        .map(|m| m[1].to_string())
        .filter(|t| allowed.is_match(t))
        .map(|t| t.split('|').next().expect("first alternative").to_string())
        .collect();
    assert!(!documented.is_empty(), "no documented commands found");
    let commands = known_commands();
    let unknown: Vec<&String> = documented
        .iter()
        .filter(|name| !commands.contains(name))
        .collect();
    assert!(
        unknown.is_empty(),
        "unknown documented commands: {unknown:?}"
    );
}

#[test]
fn all_relative_markdown_links_resolve() {
    let pages = load_pages();
    let root = repo_root();
    let link = Regex::new(r"\[[^\]]+\]\(([^)]+)\)").unwrap();
    let external = Regex::new(r"^(?:https?:|mailto:|#)").unwrap();
    let mut missing: Vec<String> = Vec::new();
    for (page, body) in &pages {
        for cap in link.captures_iter(body) {
            let target = &cap[1];
            if target.is_empty() || external.is_match(target) {
                continue;
            }
            let path = target.split('#').next().unwrap_or("");
            if path.is_empty() {
                continue;
            }
            let dir = Path::new(page).parent().unwrap_or(Path::new(""));
            let resolved = root.join(dir).join(decode_uri_component(path));
            if !resolved.exists() {
                missing.push(format!("{page} links to missing {target}"));
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

#[test]
fn the_security_overview_states_what_an_unscreened_request_does_issue_663() {
    // The perimeter's user-facing contract, which lives in the security
    // concept page (the README links to it). Each claim is checked against
    // the code it describes, so the docs cannot drift back to the fail-open
    // wording while the screener holds.
    let pages = load_pages();
    let readme = pages.get("README.md").cloned().unwrap_or_default();
    assert!(readme.contains("docs/concepts/security-and-trust.md"));
    let security = Regex::new(r"\s+")
        .unwrap()
        .replace_all(
            pages
                .get("docs/concepts/security-and-trust.md")
                .map(String::as_str)
                .unwrap_or(""),
            " ",
        )
        .to_string();
    let screen_source = read("app/engine/src/turn/screen.rs");
    let notify_line = "I held an untrusted request because I could not screen it";
    assert!(screen_source.contains(notify_line));
    assert!(security.contains(notify_line));
    assert!(security.contains("no threat score"));
    assert!(security.contains("the request does not run"));
    assert!(security.contains("cancels it"));

    // The removed opt-out: documented as gone, and gone from the settings.
    assert!(Regex::new(r"`\[jev\.judge\] fail_closed` key was removed")
        .unwrap()
        .is_match(&security));
    let config_source = read("app/engine/src/config/load.rs");
    assert!(!config_source.contains("fail_closed"));

    // The log line operators are pointed at exists under that name.
    assert!(security.contains("`screen: judge call`"));
    assert!(screen_source.contains("\"screen: judge call\""));
}

#[test]
fn keeps_temporary_plans_out_of_permanent_documentation() {
    let pages = load_pages();
    let public_docs: String = pages
        .iter()
        .filter(|(path, _)| !is_contributor_doc(path))
        .map(|(_, body)| body.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!repo_root().join("docs/plans").exists());
    for obsolete in [
        "src/repl/index.ts",
        "current shape is CLI only",
        "Telegram is the only adapter today",
        "memory/decisions.md",
    ] {
        assert!(
            !public_docs.contains(obsolete),
            "obsolete public guidance survived: {obsolete}"
        );
    }
}

const INVARIANTS: &str = "docs/contributing/invariants/";

#[test]
fn every_invariant_is_filed_once_and_indexed_once_with_the_same_number_file_and_title() {
    let pages = load_pages();
    let index = pages.get("AGENTS.md").cloned().unwrap_or_default();
    let mut indexed: BTreeMap<u32, String> = BTreeMap::new();
    let entry = Regex::new(
        r"(?m)^- \[(\d+)\]\(docs/contributing/invariants/([a-z-]+\.md)#inv-(\d+)\) (.+)$",
    )
    .unwrap();
    for cap in entry.captures_iter(&index) {
        let n: u32 = cap[1].parse().expect("invariant number");
        assert_eq!(&cap[3], &cap[1], "index entry {n} links to inv-{}", &cap[3]);
        assert!(!indexed.contains_key(&n), "invariant {n} is indexed twice");
        indexed.insert(n, format!("{}: {}", &cap[2], &cap[4]));
    }
    let area_pages: Vec<(&String, &String)> = pages
        .iter()
        .filter(|(path, _)| path.starts_with(INVARIANTS) && !path.ends_with("/README.md"))
        .collect();
    let anchor = Regex::new(r#"(?m)^<a id="inv-(\d+)"></a>\n### (\d+)\. (.+)$"#).unwrap();
    let heading = Regex::new(r"(?m)^### \d+\. ").unwrap();
    let mut filed: BTreeMap<u32, String> = BTreeMap::new();
    for (path, body) in &area_pages {
        let file = &path[INVARIANTS.len()..];
        let n_anchor = anchor.captures_iter(body).count();
        let n_heading = heading.find_iter(body).count();
        assert_eq!(
            n_anchor, n_heading,
            "{path}: every numbered heading needs an <a id=\"inv-N\"> anchor"
        );
        for cap in anchor.captures_iter(body) {
            let n: u32 = cap[1].parse().expect("invariant number");
            assert_eq!(
                &cap[2], &cap[1],
                "{path}: anchor inv-{n} sits on invariant {}",
                &cap[2]
            );
            assert!(!filed.contains_key(&n), "invariant {n} is filed twice");
            let title = cap[3].trim_end();
            filed.insert(n, format!("{file}: {title}"));
        }
    }
    assert!(!filed.is_empty(), "no invariants filed");
    let indexed_keys: Vec<u32> = indexed.keys().copied().collect();
    let filed_keys: Vec<u32> = filed.keys().copied().collect();
    assert_eq!(indexed_keys, filed_keys);
    for (n, entry) in &filed {
        assert_eq!(
            indexed.get(n).map(String::as_str),
            Some(entry.as_str()),
            "index entry for {n}"
        );
    }
}

#[test]
fn every_inv_link_lands_on_an_anchor_in_the_page_it_names() {
    let pages = load_pages();
    let root = repo_root();
    let link = Regex::new(r"\]\(([^)#\s]*)#(inv-\d+)\)").unwrap();
    for (page, body) in &pages {
        for cap in link.captures_iter(body) {
            let target: PathBuf = if cap[1].is_empty() {
                root.join(page)
            } else {
                root.join(Path::new(page).parent().unwrap_or(Path::new("")))
                    .join(&cap[1])
            };
            let text = std::fs::read_to_string(&target).unwrap_or_else(|e| {
                panic!("{page} links to missing {}#{} ({e})", &cap[1], &cap[2])
            });
            assert!(
                text.contains(&format!("<a id=\"{}\"></a>", &cap[2])),
                "{page} links to missing {}#{}",
                &cap[1],
                &cap[2]
            );
        }
    }
}

fn collect_files(dir: &Path, rel: &str, suffix: &str, out: &mut Vec<String>) {
    let here = if rel.is_empty() {
        dir.to_path_buf()
    } else {
        dir.join(rel)
    };
    let Ok(entries) = std::fs::read_dir(&here) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    for name in names {
        // Build output and installed deps are not source: walking them made
        // the scan slow on a working tree (nothing cited there is a comment).
        if name == "target" || name == "node_modules" {
            continue;
        }
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = here.join(&name);
        if path.is_dir() {
            collect_files(dir, &child, suffix, out);
        } else if name.ends_with(suffix) {
            out.push(child);
        }
    }
}

#[test]
fn every_invariant_cited_by_number_exists() {
    let pages = load_pages();
    let index = pages.get("AGENTS.md").cloned().unwrap_or_default();
    let known: Vec<u32> = Regex::new(r"(?m)^- \[(\d+)\]\((\S+)\)")
        .unwrap()
        .captures_iter(&index)
        .map(|m| m[1].parse().expect("number"))
        .collect();
    let root = repo_root();
    let cite = |where_: &str, text: &str, pattern: &Regex| {
        for cap in pattern.captures_iter(text) {
            let n: u32 = cap[1].parse().expect("number");
            assert!(known.contains(&n), "{where_} cites unknown invariant {n}");
        }
    };
    let doc_cite = Regex::new(r"\b[Ii]nvariants? (\d+)\b").unwrap();
    let code_cite = Regex::new(r"\bAGENTS(?:\.md)? invariants? (\d+)\b").unwrap();
    for (page, body) in &pages {
        if page == "AGENTS.md" || page.starts_with("docs/contributing/") {
            cite(page, body, &doc_cite);
        }
    }
    // The TypeScript tree is what these comments lived in before the port;
    // the Rust tree is where they live now. Both are scanned if present.
    for (dir, suffix, pattern) in [
        ("src", ".ts", &code_cite),
        ("app", ".rs", &code_cite),
        ("tests", ".ts", &code_cite),
    ] {
        let mut files = Vec::new();
        collect_files(&root, dir, suffix, &mut files);
        for f in files {
            let body = std::fs::read_to_string(root.join(&f)).unwrap_or_default();
            cite(&f, &body, pattern);
        }
    }
}

#[test]
fn the_agents_md_path_map_names_paths_that_exist() {
    let pages = load_pages();
    let index = pages.get("AGENTS.md").cloned().unwrap_or_default();
    let root = repo_root();
    let row =
        Regex::new(r"(?m)^\| (.+) \| \[[^\]]+\]\(docs/contributing/invariants/[a-z-]+\.md\) \|$")
            .unwrap();
    let span = Regex::new(r"`([^`]+)`").unwrap();
    let rows = row.captures_iter(&index).count();
    assert!(rows > 0, "no path-map rows found in AGENTS.md");
    for cap in row.captures_iter(&index) {
        for sp in span.captures_iter(&cap[1]) {
            let path = &sp[1];
            let found = if path.contains('*') || path.contains('{') {
                glob_has_match(path)
            } else {
                root.join(path).exists()
            };
            assert!(found, "AGENTS.md path map names missing {path}");
        }
    }
}

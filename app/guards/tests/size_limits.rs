//! The new chat app stays small (#1283, "Keeping it small"). Every pull request
//! reports how much code and download each part has, and going over a limit fails.
//!
//! The limits come from today's app, measured on 2026-12-31: about 325,000 lines
//! counted the way this file counts them, 34,000 of them our own chat logic, and
//! 1,825 KB downloaded before a new account sees its chat list. The Rust core with
//! its database was 760 KB in the browser trial. Raising a limit is the principal's
//! decision, so do it in a change of its own that says why.

use phantomyard_guards::repo_root;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

/// Folder under `app/` and the most lines of code it may have: 40,000 together.
const CODE: [(&str, usize); 5] = [
    ("chat-protocol", 4_000),
    ("chat-core", 12_000),
    ("chat-native", 3_000),
    ("chat-web", 3_000),
    ("ui", 18_000),
];

/// What the browser downloads for a first visit, compressed with brotli.
/// `true` counts the Rust core, `false` everything else a first visit loads.
const DOWNLOAD_KB: [(&str, bool, usize); 2] = [("Rust core", true, 1_100), ("screens", false, 400)];

/// Projects that are not part of the new chat app.
const OTHER: [&str; 6] = [
    "console",
    "contract",
    "engine",
    "guards",
    "manifest",
    "src-tauri",
];

/// Lines of code, without tests, generated files, blank lines and lines that are
/// only a comment.
fn code_lines(dir: &Path) -> usize {
    let mut lines = 0;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.path().is_dir() {
            let skip = ["tests", "generated", "node_modules", "dist", "target"];
            if !skip.contains(&&*name) {
                lines += code_lines(&entry.path());
            }
            continue;
        }
        let (stem, extension) = name.rsplit_once('.').unwrap_or((&name, ""));
        let test = stem == "tests" || stem.ends_with("_tests") || stem.ends_with(".test");
        if !test && ["rs", "ts", "tsx", "css"].contains(&extension) {
            lines += count(&std::fs::read_to_string(entry.path()).unwrap());
        }
    }
    lines
}

fn count(text: &str) -> usize {
    // One test module, up to its closing brace in the first column. In a form
    // rustfmt would not write, it does not match and so it counts as code.
    static TEST_MODULE: LazyLock<Regex> = LazyLock::new(|| {
        let start = r"^#\[cfg\((all\()?test\b[^\n]*\n(#\[[^\n]*\n)*mod \w+ \{";
        Regex::new(&format!(r"(?m){start}(\}}|\r?\n(?s:.*?)^\}})")).unwrap()
    });
    let comment = |line: &str| ["//", "/*", "* ", "*/"].iter().any(|c| line.starts_with(c));
    TEST_MODULE
        .replace_all(text, "")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "*" && !comment(line))
        .count()
}

/// Compressed kilobytes of the built app's files: the core's, or all others.
fn download_kb(built: &Path, core: bool) -> usize {
    fn bytes(dir: &Path, core: bool) -> usize {
        let mut total = 0;
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += bytes(&path, core);
            } else if path.extension().is_some_and(|e| e == "wasm") == core
                && path.extension().is_none_or(|e| e != "map")
            {
                let mut file = std::fs::File::open(&path).unwrap();
                let mut packed = Vec::new();
                let settings = brotli::enc::BrotliEncoderParams::default();
                brotli::BrotliCompress(&mut file, &mut packed, &settings).unwrap();
                total += packed.len();
            }
        }
        total
    }
    bytes(built, core).div_ceil(1024)
}

/// The report, and the parts that are over their limit.
fn check(app: &Path) -> (String, Vec<String>) {
    let mut report = String::from("| New chat app | Now | Limit |\n|---|---|---|\n");
    let mut over = Vec::new();
    let mut row = |part: &str, unit: &str, now: usize, limit: usize| {
        writeln!(report, "| {part} | {now} {unit} | {limit} |").unwrap();
        if now > limit {
            over.push(format!("{part} has {now} {unit}, the limit is {limit}"));
        }
    };
    for (part, limit) in CODE {
        if app.join(part).is_dir() {
            row(part, "lines", code_lines(&app.join(part)), limit);
        }
    }
    let built = app.join("ui/dist");
    if built.is_dir() {
        for (part, core, limit) in DOWNLOAD_KB {
            row(part, "KB download", download_kb(&built, core), limit);
        }
    }
    (report, over)
}

#[test]
fn the_new_chat_app_stays_within_its_limits() {
    let app = repo_root().join("app");
    // Without the built screens there is no download to measure, so CI has to
    // build them before this test.
    let in_ci = std::env::var_os("CI").is_some();
    assert!(
        !in_ci || !app.join("ui/package.json").exists() || app.join("ui/dist").is_dir(),
        "build app/ui before the guards, so its download size is checked"
    );
    let (report, over) = check(&app);
    println!("{report}");
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        let mut file = options.append(true).create(true).open(summary).unwrap();
        writeln!(file, "{report}").unwrap();
    }
    assert!(over.is_empty(), "{over:#?}");
}

#[test]
fn every_project_in_app_has_a_limit_or_is_not_the_chat_app() {
    for entry in std::fs::read_dir(repo_root().join("app"))
        .unwrap()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().to_string();
        let project = ["Cargo.toml", "package.json"]
            .iter()
            .any(|file| entry.path().join(file).exists());
        let known = OTHER.contains(&&*name) || CODE.iter().any(|(part, _)| *part == name);
        assert!(!project || known, "give app/{name} a limit in {}", file!());
    }
}

#[test]
fn only_the_test_module_itself_is_left_out() {
    let tests = "#[cfg(test)]\nmod tests {\n    fn a() {\n        b();\n    }\n}\n";
    let empty = "#[cfg(test)]\n#[allow(unused)]\nmod tests {}\n";
    let code = "fn sent() {\n    more();\n}\n";
    assert_eq!(count(&format!("{code}{tests}")), 3);
    assert_eq!(
        count(&format!("{tests}{code}{empty}{code}{tests}{code}")),
        9
    );
    let windows = format!("{tests}{code}").replace('\n', "\r\n");
    assert_eq!(count(&windows), 3);
    // Without a clear end nothing is left out.
    let unclear = "#[cfg(test)]\nmod tests { fn a() {} }\n";
    assert_eq!(count(&format!("{unclear}{code}")), 5);
}

#[test]
fn a_part_over_its_limit_is_named() {
    let app = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &[u8]| {
        let path = app.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let code = "let a = 1;\n".repeat(3_000);
    let source = format!("// why\n\n/* more\n * text\n */\n{code}");
    let tests = format!("#[cfg(test)]\nmod tests {{\n{code}}}\n");
    write("chat-web/src/lib.rs", format!("{source}{tests}").as_bytes());
    write("chat-web/src/store_tests.rs", code.as_bytes());
    write("chat-web/tests/live.rs", code.as_bytes());
    write("ui/src/list.test.ts", code.as_bytes());
    let (report, over) = check(app.path());
    assert!(report.contains("| chat-web | 3000 lines | 3000 |"));
    assert!(report.contains("| ui | 0 lines | 18000 |"));
    assert!(over.is_empty(), "{over:?}");

    write("chat-web/src/more.rs", b"let b = 2;\n");
    // Bytes that do not compress, 500 KB of them.
    let mut seed = 1u32;
    let noise: Vec<u8> = std::iter::repeat_with(|| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as u8
    })
    .take(500 * 1024)
    .collect();
    write("ui/dist/core.wasm", &noise);
    let (_, over) = check(app.path());
    assert_eq!(over, ["chat-web has 3001 lines, the limit is 3000"]);

    write("ui/dist/assets/app.js", &noise);
    write("ui/dist/assets/app.js.map", &noise);
    let (_, over) = check(app.path());
    assert_eq!(over.len(), 2);
    assert!(
        over[1].starts_with("screens has 501 KB download"),
        "{over:?}"
    );
}

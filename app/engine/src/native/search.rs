//! The `ls`, `find` and `grep` tools (pi `core/tools/{ls,find,grep}.ts`).
//!
//! pi runs `fd` and `rg`, downloading both on first use. This walks and
//! searches with the libraries those two are built from, so there is nothing
//! to download and Windows needs no matcher of its own. Results come sorted by
//! path; `fd` and `rg` print in the order their threads finish.

use std::io::{self, Read};
use std::path::{Path, MAIN_SEPARATOR};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use globset::GlobBuilder;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};
use ignore::{
    overrides::{Override, OverrideBuilder},
    DirEntry, WalkBuilder, WalkState,
};

use super::files::{refuse_special, Dirs, ToolOutput};
use super::paths::resolve_to_cwd;
use super::truncate::{format_size, truncate_head_bytes, DEFAULT_MAX_BYTES};
use crate::turn::harness::AbortSignal;

const LS_LIMIT: f64 = 500.0;
const FIND_LIMIT: f64 = 1000.0;
const GREP_LIMIT: f64 = 100.0;
const GREP_MAX_LINE_LENGTH: usize = 500;
/// A longer line, as in a disk image, ends the search instead of the app.
const MAX_LINE_BYTES: usize = 256 * 1024 * 1024;
const ABORTED: &str = "Operation aborted";

/// 0 would find nothing and call that the answer, so it means 1.
fn limit_of(limit: Option<f64>, default: f64) -> usize {
    limit.unwrap_or(default).max(1.0) as usize
}

fn dir_arg(path: Option<&str>) -> &str {
    path.filter(|path| !path.is_empty()).unwrap_or(".")
}

/// Cut `lines` to the byte cap and say what was left out.
fn finish(lines: &[String], mut notices: Vec<String>, after: Option<String>) -> ToolOutput {
    let t = truncate_head_bytes(&lines.join("\n"));
    let truncated = t.by.is_some();
    if truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
    }
    notices.extend(after);
    let mut text = t.content;
    if !notices.is_empty() {
        text += &format!("\n\n[{}]", notices.join(". "));
    }
    ToolOutput {
        text,
        image: None,
        truncated,
    }
}

/// `ls`.
pub fn ls(dirs: Dirs<'_>, path: Option<&str>, limit: Option<f64>) -> Result<ToolOutput, String> {
    let dir = resolve_to_cwd(dir_arg(path), dirs.cwd, dirs.home);
    let limit = limit_of(limit, LS_LIMIT);
    if !dir.exists() {
        return Err(format!("Path not found: {}", dir.display()));
    }
    if !dir.is_dir() {
        return Err(format!("Not a directory: {}", dir.display()));
    }
    let mut names = std::fs::read_dir(&dir)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|e| format!("Cannot read directory: {e}"))?;
    names.sort_by_cached_key(|name| (name.to_string_lossy().to_lowercase(), name.clone()));
    let mut lines = Vec::new();
    let mut more = false;
    for name in names {
        if lines.len() == limit {
            more = true;
            break;
        }
        // A broken link is left out.
        let Ok(meta) = std::fs::metadata(dir.join(&name)) else {
            continue;
        };
        let slash = if meta.is_dir() { "/" } else { "" };
        lines.push(format!("{}{slash}", name.to_string_lossy()));
    }
    if lines.is_empty() {
        return Ok(String::from("(empty directory)").into());
    }
    let notices = more.then(|| {
        let next = limit.saturating_mul(2);
        format!("{limit} entries limit reached. Use limit={next} for more")
    });
    Ok(finish(&lines, notices.into_iter().collect(), None))
}

fn limit_notice(limit: usize, what: &str) -> String {
    let next = limit.saturating_mul(2);
    format!("{limit} {what} limit reached. Use limit={next} for more, or refine pattern")
}

/// `path` below `root` with `/` between its parts, or None outside it.
fn relative(path: &Path, root: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?.to_string_lossy();
    (!path.is_empty()).then(|| path.replace(MAIN_SEPARATOR, "/"))
}

/// Visit everything below `root` that no ignore file excludes, hidden entries
/// included, until the walk ends, `visit` says stop or the call is aborted.
fn walk(
    walker: &WalkBuilder,
    abort: &AbortSignal,
    visit: impl Fn(Result<DirEntry, ignore::Error>) -> WalkState + Sync,
) -> Result<(), String> {
    walker.build_parallel().run(|| {
        Box::new(|entry| match abort.is_aborted() {
            true => WalkState::Quit,
            false => visit(entry),
        })
    });
    match abort.is_aborted() {
        true => Err(ABORTED.into()),
        false => Ok(()),
    }
}

fn walker(root: &Path, own_ignore_file: &str) -> WalkBuilder {
    let mut walker = WalkBuilder::new(root);
    walker
        .hidden(false)
        .add_custom_ignore_filename(own_ignore_file);
    walker
}

/// `find`. A pattern with a `/` is matched against the path below the search
/// directory, any other against the name alone.
pub fn find(
    dirs: Dirs<'_>,
    pattern: &str,
    path: Option<&str>,
    limit: Option<f64>,
    abort: &AbortSignal,
) -> Result<ToolOutput, String> {
    let root = resolve_to_cwd(dir_arg(path), dirs.cwd, dirs.home);
    let limit = limit_of(limit, FIND_LIMIT);
    if !root.is_dir() {
        return Err(format!(
            "Search path '{}' is not a directory.",
            root.display()
        ));
    }
    // Windows separates paths with `\`; elsewhere it escapes a glob character.
    let pattern = if cfg!(windows) {
        pattern.replace('\\', "/")
    } else {
        pattern.to_owned()
    };
    let pattern = pattern.trim_start_matches("./");
    // `fd` takes an empty pattern for every entry.
    let pattern = if pattern.is_empty() { "*" } else { pattern };
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(true)
        // Smart case: a pattern without capitals matches any case.
        .case_insensitive(pattern == pattern.to_lowercase())
        .build()
        .map_err(|e| e.to_string())?
        .compile_matcher();
    let by_path = pattern.contains('/');
    let absolute = Path::new(pattern).is_absolute();

    let mut walker = walker(&root, ".fdignore");
    // Outside a repository .gitignore counts too. Inside one, git's own rule
    // holds: a parent's .gitignore stops at a nested repository.
    walker.require_git(root.ancestors().any(|dir| dir.join(".git").exists()));
    let found = Mutex::new(Vec::new());
    walk(&walker, abort, |entry| {
        let Ok(entry) = entry else {
            return WalkState::Continue;
        };
        let Some(mut path) = relative(entry.path(), &root) else {
            return WalkState::Continue;
        };
        let matches = if absolute {
            let full = entry.path().to_string_lossy();
            glob.is_match(full.replace(MAIN_SEPARATOR, "/"))
        } else if by_path {
            glob.is_match(&path)
        } else {
            glob.is_match(entry.file_name())
        };
        if !matches {
            return WalkState::Continue;
        }
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            path.push('/');
        }
        let mut found = found.lock().unwrap_or_else(|e| e.into_inner());
        found.push(path);
        // One past the limit proves there is more.
        match found.len() > limit {
            true => WalkState::Quit,
            false => WalkState::Continue,
        }
    })?;
    let mut found = found.into_inner().unwrap_or_else(|e| e.into_inner());
    if found.is_empty() {
        return Ok(String::from("No files found matching pattern").into());
    }
    let more = found.len() > limit;
    found.truncate(limit);
    found.sort_unstable();
    let notices = more.then(|| limit_notice(limit, "results"));
    Ok(finish(&found, notices.into_iter().collect(), None))
}

/// The arguments of `grep`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Grep<'a> {
    pub pattern: &'a str,
    pub path: Option<&'a str>,
    pub glob: Option<&'a str>,
    pub ignore_case: bool,
    pub literal: bool,
    pub context: Option<f64>,
    pub limit: Option<f64>,
}

struct Line {
    number: u64,
    text: String,
    cut: bool,
    is_match: bool,
}

/// At most the first `max` UTF-16 units of `line`, in whole characters.
fn truncate_line(line: &str, max: usize) -> (String, bool) {
    let mut units = 0;
    for (at, c) in line.char_indices() {
        units += c.len_utf16();
        if units > max {
            return (format!("{}... [truncated]", &line[..at]), true);
        }
    }
    (line.to_owned(), false)
}

/// The lines of one file the answer could need: up to the last allowed match,
/// its trailing context, and proof of one more match.
struct Hits {
    lines: Vec<Line>,
    limit: usize,
    context: u64,
    matches: usize,
    /// Where the trailing context of the last allowed match ends.
    window: u64,
}

impl Hits {
    fn push(&mut self, number: Option<u64>, bytes: &[u8], is_match: bool) {
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let (text, cut) = truncate_line(text, GREP_MAX_LINE_LENGTH);
        self.lines.push(Line {
            number: number.unwrap_or_default(),
            text,
            cut,
            is_match,
        });
    }

    fn wants_more(&self, number: u64) -> bool {
        self.matches <= self.limit || number < self.window
    }
}

impl Sink for Hits {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let number = found.line_number().unwrap_or_default();
        self.push(found.line_number(), found.bytes(), true);
        self.matches += 1;
        if self.matches == self.limit {
            self.window = number.saturating_add(self.context);
        }
        Ok(self.wants_more(number))
    }

    fn context(&mut self, _: &Searcher, line: &SinkContext<'_>) -> io::Result<bool> {
        let number = line.line_number().unwrap_or_default();
        let past = self.matches >= self.limit && number > self.window;
        if !past && *line.kind() != SinkContextKind::Other {
            self.push(line.line_number(), line.bytes(), false);
        }
        Ok(self.wants_more(number))
    }
}

/// Ends a long search of one file when the call is aborted.
struct Abortable<'a, R> {
    from: R,
    abort: &'a AbortSignal,
}

impl<R: Read> Read for Abortable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.abort.is_aborted() {
            true => Err(io::Error::other(ABORTED)),
            false => self.from.read(buf),
        }
    }
}

struct Search<'a> {
    matcher: RegexMatcher,
    context: usize,
    limit: usize,
    abort: &'a AbortSignal,
}

impl Search<'_> {
    fn file(&self, path: &Path, binary: BinaryDetection) -> io::Result<Vec<Line>> {
        let mut hits = Hits {
            lines: Vec::new(),
            limit: self.limit,
            context: self.context as u64,
            matches: 0,
            window: 0,
        };
        let from = Abortable {
            from: std::fs::File::open(path)?,
            abort: self.abort,
        };
        SearcherBuilder::new()
            .line_number(true)
            .before_context(self.context)
            .after_context(self.context)
            .binary_detection(binary)
            .heap_limit(Some(MAX_LINE_BYTES))
            .build()
            .search_reader(&self.matcher, from, &mut hits)?;
        Ok(hits.lines)
    }
}

/// `grep`.
pub fn grep(dirs: Dirs<'_>, args: Grep<'_>, abort: &AbortSignal) -> Result<ToolOutput, String> {
    let root = resolve_to_cwd(dir_arg(args.path), dirs.cwd, dirs.home);
    if !root.exists() {
        return Err(format!("Path not found: {}", root.display()));
    }
    let limit = limit_of(args.limit, GREP_LIMIT);
    let search = Search {
        matcher: RegexMatcherBuilder::new()
            .multi_line(true)
            .unicode(true)
            .octal(false)
            .case_insensitive(args.ignore_case)
            .fixed_strings(args.literal)
            .line_terminator(Some(b'\n'))
            .ban_byte(Some(0))
            .build_many(&[args.pattern])
            .map_err(|e| e.to_string())?,
        context: args.context.unwrap_or_default().max(0.0) as usize,
        limit,
        abort,
    };

    let mut only = OverrideBuilder::new(&root);
    if let Some(glob) = args.glob.filter(|glob| !glob.is_empty()) {
        let (not, glob) = match glob.strip_prefix('!') {
            Some(glob) => ("!", glob),
            None => ("", glob),
        };
        only.add(&format!("{not}{}", glob.trim_start_matches("./")))
            .map_err(|e| e.to_string())?;
    }
    let only = only.build().map_err(|e| e.to_string())?;

    let files = if root.is_dir() {
        search_dir(&root, only, &search)?
    } else {
        refuse_special(&root)?;
        let lines = search
            // A file asked for by name is searched even when it is binary.
            .file(&root, BinaryDetection::none())
            .map_err(|e| match abort.is_aborted() {
                true => ABORTED.to_owned(),
                false => format!("{}: {e}", root.display()),
            })?;
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        vec![(name.into_owned(), lines)]
    };
    Ok(format_matches(&files, limit, search.context as u64))
}

type FileLines = (String, Vec<Line>);

fn search_dir(root: &Path, only: Override, search: &Search<'_>) -> Result<Vec<FileLines>, String> {
    let mut walker = walker(root, ".rgignore");
    walker.overrides(only);
    let files = Mutex::new(Vec::new());
    let errors = Mutex::new(Vec::new());
    let matches = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let failed = |e: String| {
        let mut errors = errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.push(e);
        WalkState::Continue
    };
    walk(&walker, search.abort, |entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return failed(e.to_string()),
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            return WalkState::Continue;
        }
        let Some(name) = relative(entry.path(), root) else {
            return WalkState::Continue;
        };
        let lines = match search.file(entry.path(), BinaryDetection::quit(0)) {
            Ok(lines) => lines,
            Err(e) => return failed(format!("{name}: {e}")),
        };
        let new = lines.iter().filter(|line| line.is_match).count();
        if new == 0 {
            return WalkState::Continue;
        }
        let mut files = files.lock().unwrap_or_else(|e| e.into_inner());
        files.push((name, lines));
        if matches.fetch_add(new, Ordering::Relaxed) + new > search.limit {
            stopped.store(true, Ordering::Relaxed);
            return WalkState::Quit;
        }
        WalkState::Continue
    })?;
    let errors = errors.into_inner().unwrap_or_else(|e| e.into_inner());
    if !errors.is_empty() && !stopped.into_inner() {
        return Err(errors.join("\n"));
    }
    let mut files = files.into_inner().unwrap_or_else(|e| e.into_inner());
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

fn format_matches(files: &[FileLines], limit: usize, context: u64) -> ToolOutput {
    let mut out = Vec::new();
    let mut cut = false;
    let mut matches = 0;
    let mut more = false;
    'files: for (name, lines) in files {
        // Set in the file of the last allowed match only.
        let mut window = None;
        for line in lines {
            let allowed = matches < limit;
            let in_window = window.is_some_and(|end| line.number <= end);
            if allowed || in_window {
                // A match in the last one's trailing context is context.
                let mark = if allowed && line.is_match { ':' } else { '-' };
                out.push(format!("{name}{mark}{}{mark} {}", line.number, line.text));
                cut |= line.cut;
            }
            if allowed && line.is_match {
                matches += 1;
                if matches == limit {
                    window = Some(line.number.saturating_add(context));
                }
            } else if !allowed {
                more |= line.is_match;
                if more && window.is_none_or(|end| line.number >= end) {
                    break 'files;
                }
            }
        }
    }
    if matches == 0 {
        return String::from("No matches found").into();
    }
    let notices = more.then(|| limit_notice(limit, "matches"));
    let after = cut.then(|| {
        format!(
            "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
        )
    });
    finish(&out, notices.into_iter().collect(), after)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn at(dir: &tempfile::TempDir) -> Dirs<'_> {
        Dirs {
            cwd: dir.path(),
            home: None,
        }
    }

    fn found(dir: &tempfile::TempDir, pattern: &str, limit: Option<f64>) -> String {
        let live = AbortSignal::new();
        find(at(dir), pattern, None, limit, &live).unwrap().text
    }

    fn matches(dir: &tempfile::TempDir, args: Grep<'_>) -> String {
        grep(at(dir), args, &AbortSignal::new()).unwrap().text
    }

    #[test]
    fn ls_sorts_marks_directories_and_says_when_it_stops() {
        let dir = tree(&[("b", ""), ("A/x", ""), (".hid", ""), ("c", "")]);
        let list = |limit| ls(at(&dir), None, limit).unwrap().text;
        assert_eq!(list(None), ".hid\nA/\nb\nc");
        assert_eq!(list(Some(4.0)), ".hid\nA/\nb\nc");
        assert_eq!(
            list(Some(0.0)),
            ".hid\n\n[1 entries limit reached. Use limit=2 for more]"
        );
        let err = |path| ls(at(&dir), Some(path), None).unwrap_err();
        assert!(err("no").starts_with("Path not found: "));
        assert!(err("b").starts_with("Not a directory: "));
        std::fs::create_dir(dir.path().join("e")).unwrap();
        let empty = ls(at(&dir), Some("e"), None).unwrap().text;
        assert_eq!(empty, "(empty directory)");
    }

    #[test]
    fn a_long_listing_is_cut_at_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..400 {
            std::fs::write(dir.path().join(format!("{i:03}{}", "x".repeat(150))), "").unwrap();
        }
        let out = ls(at(&dir), None, None).unwrap();
        assert!(out.truncated);
        assert!(out.text.ends_with("\n\n[50.0KB limit reached]"));
        assert!(!ls(at(&dir), None, Some(9.0)).unwrap().truncated);
    }

    #[test]
    fn find_matches_names_or_paths_below_the_directory() {
        let dir = tree(&[
            ("src/a.ts", ""),
            ("src/deep/b.ts", ""),
            ("pkg/src/c.ts", ""),
            (".hid/D.TS", ""),
        ]);
        assert_eq!(
            found(&dir, "*.ts", None),
            ".hid/D.TS\npkg/src/c.ts\nsrc/a.ts\nsrc/deep/b.ts"
        );
        assert_eq!(found(&dir, "*.TS", None), ".hid/D.TS");
        assert_eq!(found(&dir, "./src/*.ts", None), "src/a.ts");
        assert_eq!(found(&dir, "**/src/*.ts", None), "pkg/src/c.ts\nsrc/a.ts");
        assert_eq!(found(&dir, "src", None), "pkg/src/\nsrc/");
        assert_eq!(found(&dir, "", None).lines().count(), 9);
        assert_eq!(found(&dir, "no", None), "No files found matching pattern");
        assert_eq!(
            found(&dir, "src/a.ts", Some(1.0)),
            "src/a.ts",
            "exactly the limit is not more than the limit"
        );
        assert!(found(&dir, "*.ts", Some(1.0))
            .ends_with("\n\n[1 results limit reached. Use limit=2 for more, or refine pattern]"));
        let live = AbortSignal::new();
        assert!(find(at(&dir), "{a", None, None, &live).is_err());
        assert!(find(at(&dir), "a", Some("no"), None, &live).is_err());
    }

    #[test]
    fn ignore_files_hide_what_they_name() {
        let dir = tree(&[
            (".gitignore", "out\n"),
            ("out/a.ts", "hit"),
            ("b.ts", "hit"),
        ]);
        // find honours .gitignore outside a repository, rg only inside one.
        assert_eq!(found(&dir, "*.ts", None), "b.ts");
        let hit = Grep {
            pattern: "hit",
            ..Grep::default()
        };
        assert_eq!(matches(&dir, hit), "b.ts:1: hit\nout/a.ts:1: hit");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert_eq!(matches(&dir, hit), "b.ts:1: hit");
        assert_eq!(found(&dir, "*.ts", None), "b.ts");
    }

    #[test]
    fn grep_options() {
        let dir = tree(&[("a.txt", "one\r\nTwo.\nthree\n"), ("s/b.md", "two\n\0")]);
        let args = Grep {
            pattern: "two",
            ..Grep::default()
        };
        // b.md is binary.
        assert_eq!(matches(&dir, args), "No matches found");
        let any_case = Grep {
            ignore_case: true,
            context: Some(1.0),
            ..args
        };
        assert_eq!(
            matches(&dir, any_case),
            "a.txt-1- one\na.txt:2: Two.\na.txt-3- three"
        );
        let binary = Grep {
            path: Some("s/b.md"),
            ..args
        };
        assert_eq!(matches(&dir, binary), "b.md:1: two");
        let literal = Grep {
            pattern: "o.",
            literal: true,
            path: Some("a.txt"),
            ..args
        };
        assert_eq!(matches(&dir, literal), "a.txt:2: Two.");
        let glob = Grep {
            pattern: "o",
            glob: Some("!./*.txt"),
            ..args
        };
        assert_eq!(matches(&dir, glob), "No matches found");
        let live = AbortSignal::new();
        for bad in [
            Grep {
                pattern: "a(",
                ..args
            },
            Grep {
                glob: Some("{a"),
                path: Some("a.txt"),
                ..args
            },
            Grep {
                path: Some("no"),
                ..args
            },
        ] {
            assert!(grep(at(&dir), bad, &live).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_match_limit_keeps_the_last_matchs_context() {
        let dir = tree(&[("f", "m1\nx\nm2\ny\nz\nm3\n")]);
        let args = |limit, context| Grep {
            pattern: "m",
            limit: Some(limit),
            context: Some(context),
            ..Grep::default()
        };
        let more = "\n\n[1 matches limit reached. Use limit=2 for more, or refine pattern]";
        assert_eq!(matches(&dir, args(1.0, 0.0)), format!("f:1: m1{more}"));
        // A match inside the window is shown as context.
        assert_eq!(
            matches(&dir, args(1.0, 2.0)),
            format!("f:1: m1\nf-2- x\nf-3- m2{more}")
        );
        assert!(!matches(&dir, args(3.0, 0.0)).contains("limit"));
    }

    #[test]
    fn long_lines_are_cut_between_characters() {
        let dir = tree(&[("f", &format!("{}😀tail", "a".repeat(499)))]);
        let args = Grep {
            pattern: "tail",
            ..Grep::default()
        };
        assert_eq!(
            matches(&dir, args),
            format!(
                "f:1: {}... [truncated]\n\n[Some lines truncated to 500 chars. Use read tool to see full lines]",
                "a".repeat(499)
            )
        );
    }

    #[test]
    fn an_aborted_call_says_so() {
        let dir = tree(&[("f", "x")]);
        let gone = AbortSignal::new();
        gone.abort();
        let args = Grep {
            pattern: "x",
            ..Grep::default()
        };
        assert_eq!(grep(at(&dir), args, &gone).unwrap_err(), ABORTED);
        let file = Grep {
            path: Some("f"),
            ..args
        };
        assert_eq!(grep(at(&dir), file, &gone).unwrap_err(), ABORTED);
        assert_eq!(find(at(&dir), "f", None, None, &gone).unwrap_err(), ABORTED);
    }
}

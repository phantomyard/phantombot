//! Dropping an image into the chat box (#729), as a pure module
//! (`src/tui/imageDrop.ts`), R8.
//!
//! A terminal never hands the app the image itself. Dropping a file onto the
//! window TYPES ITS PATH, as if the user had pasted it: Terminal.app and
//! iTerm2 escape spaces with backslashes (`/Users/me/Screenshot\ 1.png `),
//! other terminals quote the path instead. No bracketed paste is enabled, so
//! the path arrives as plain typed text, in one read or several: a read
//! boundary is not a drop boundary. The chat box therefore judges a RUN of
//! typed text, once the input has been quiet for [`DROP_SETTLE_MS`] or another
//! key arrives, never a single read.
//!
//! When a run is ONLY such paths and every one is an image file, the chat box
//! shows `[Image #1]`, `[Image #2]`, … instead, and the files are copied into
//! the conversation's inbox right away: a macOS screenshot thumbnail points
//! into a temporary folder that is gone a few seconds after the drop. On
//! submit, every token still in the text becomes an `[attached: <abs-path>]`
//! line, the same convention Telegram, PhantomChat and ACP use, so the harness
//! reads the image exactly as it reads a Telegram photo.
//!
//! Anything else is pasted as text, exactly as before: a run with a word in
//! it, a path that does not exist, a non-image file, an image over the cap.

use std::collections::BTreeMap;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

/// The formats Telegram photos and ACP images arrive in (`extensionFromMime`).
pub const DROPPABLE_IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp"];

/// How long the input must be quiet before a run of typed text is judged as a
/// possible drop. A read boundary is not a drop boundary, so the end of a drop
/// comes from time, never from the bytes: long enough for the rest of a path
/// cut between reads, short enough that the path only flickers before it turns
/// into `[Image #1]`. Any other key ends the run at once, so this is a ceiling,
/// not a delay every drop pays before Enter.
pub const DROP_SETTLE_MS: u64 = 75;

/// Same cap as a pasted ACP image (`ACP_MAX_IMAGE_BYTES`).
pub const MAX_DROPPED_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// What separates dropped paths: ASCII whitespace only. JavaScript's `\s` also
/// matches U+202F, which macOS puts before "AM"/"PM" in a 12-hour-clock
/// screenshot name ("Screenshot … 3.01.02\u{202f}PM.png") and does not escape.
fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// `^[A-Za-z]:[\\/]` — a Windows drive root at the start of `chars`.
fn is_windows_drive(chars: &[char]) -> bool {
    chars.len() >= 3
        && chars[0].is_ascii_alphabetic()
        && chars[1] == ':'
        && (chars[2] == '\\' || chars[2] == '/')
}

fn is_absolute_path(p: &str) -> bool {
    // Explicit rather than a platform call, so a drop parses the same way
    // whatever platform runs the tests.
    p.starts_with('/') || {
        let c: Vec<char> = p.chars().take(3).collect();
        is_windows_drive(&c)
    }
}

/// Node's `os.homedir()` on Windows prefers `USERPROFILE` (then
/// `HOMEDRIVE` + `HOMEPATH`); this reads `HOME` first then `USERPROFILE`, which
/// differs only on a Windows box where both are set to different directories
/// (common under Git Bash). On POSIX `HOME` is what Node reads first.
fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default()
}

/// Split a pasted chunk into the paths a terminal typed for a file drop.
///
/// Returns `None` unless the WHOLE chunk is one or more absolute paths
/// separated by ASCII whitespace (`is_separator`). Backslash escapes are undone
/// in POSIX paths only: in `C:\Users\me` the backslash is the separator, and a
/// Windows terminal quotes a path with spaces instead of escaping them.
pub fn split_dropped_paths(chunk: &str) -> Option<Vec<String>> {
    let s = chunk.trim_matches(|c: char| is_separator(c));
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && is_separator(chars[i]) {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut path = String::new();
        let quote = chars[i];
        if quote == '\'' || quote == '"' {
            let end = i + 1 + chars[i + 1..].iter().position(|c| *c == quote)?;
            path.extend(&chars[i + 1..end]);
            i = end + 1;
            // `'/a.png'x` is not a path followed by a separator.
            if i < chars.len() && !is_separator(chars[i]) {
                return None;
            }
        } else {
            let windows = is_windows_drive(&chars[i..]);
            while i < chars.len() && !is_separator(chars[i]) {
                if chars[i] == '\\' && !windows && i + 1 < chars.len() {
                    path.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                path.push(chars[i]);
                i += 1;
            }
        }
        if let Some(rest) = path.strip_prefix("~/") {
            path = join_path(&home_dir(), rest);
        }
        if !is_absolute_path(&path) {
            return None;
        }
        paths.push(path);
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

/// Node's `path.join(a, b)` for a tilde target: join with the platform
/// separator and normalise — repeated separators collapse, `.` and `..`
/// segments resolve, and a trailing separator in the remainder is PRESERVED
/// (`path.posix.join('/home/u', 'a/') === '/home/u/a/'`; an empty remainder
/// stays `<home>` with no slash). `PathBuf::join` only concatenates, so
/// `~//x.png` or `~/a/../b.png` would keep the raw segments where Node gives
/// `<home>/x.png` / `<home>/b.png`.
///
/// Platform-dependent exactly as Node's is (`/` on POSIX, `\` on Windows).
fn join_path(base: &str, rest: &str) -> String {
    let windows = cfg!(windows);
    let sep = if windows { '\\' } else { '/' };
    let is_sep = |c: char| c == '/' || (windows && c == '\\');
    let combined = format!("{base}{sep}{rest}");
    let (prefix, tail) = if windows
        && combined.len() >= 2
        && combined.as_bytes()[0].is_ascii_alphabetic()
        && combined.as_bytes()[1] == b':'
    {
        combined.split_at(2)
    } else {
        ("", combined.as_str())
    };
    let rooted = tail.starts_with(is_sep);
    let mut segs: Vec<&str> = Vec::new();
    for seg in tail.split(is_sep) {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(segs.last(), Some(last) if *last != "..") {
                    segs.pop();
                } else if !rooted {
                    segs.push("..");
                }
            }
            other => segs.push(other),
        }
    }
    let mut out = String::from(prefix);
    if rooted {
        out.push(sep);
    }
    out.push_str(&segs.join(&sep.to_string()));
    if !rest.is_empty() && rest.ends_with(is_sep) && !out.ends_with(sep) {
        out.push(sep);
    }
    if out.is_empty() {
        out.push('.');
    }
    out
}

/// Node's `path.extname`: the suffix from the last dot in the final segment,
/// or "" when there is none (a dotfile like `.png` has no extension). Node
/// steps back over trailing path separators first, so `x.png/` still has the
/// extension `.png`.
///
/// Node's `extname` is platform-dependent (POSIX splits on `/` only); this
/// port splits on both `/` and `\` everywhere, so a path like `a.b\c` gets
/// `""` here and `.b\c` on POSIX. That is deliberate: a drop parses the same
/// way whatever platform runs it.
fn extname(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if base.is_empty() || base == "." || base == ".." {
        return String::new();
    }
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => base[i..].to_string(),
    }
}

/// Whether a path names a format the vision path takes, by extension.
pub fn is_droppable_image(path: &str) -> bool {
    let ext = extname(path).to_lowercase();
    DROPPABLE_IMAGE_EXTENSIONS.contains(&ext.as_str())
}

/// Copy the images a chunk names into `inbox` and return their new paths, in
/// drop order. `None`, with nothing written, unless EVERY path is an existing,
/// non-empty image file within the cap: a drop is all images or it is plain
/// text, never half of each.
///
/// Files are named by content hash, as ACP names a pasted image, so dropping
/// the same screenshot twice writes one file.
pub fn stash_dropped_images(chunk: &str, inbox: &str) -> Option<Vec<String>> {
    let paths = split_dropped_paths(chunk)?;
    if !paths.iter().all(|p| is_droppable_image(p)) {
        return None;
    }
    let mut files: Vec<(Vec<u8>, String)> = Vec::new();
    for path in &paths {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_DROPPED_IMAGE_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        files.push((bytes, extname(path).to_lowercase()));
    }
    std::fs::create_dir_all(inbox).ok()?;
    let mut out: Vec<String> = Vec::with_capacity(files.len());
    for (bytes, ext) in files {
        let sha = hex16(&bytes);
        let dest = PathBuf::from(inbox).join(format!("{sha}{ext}"));
        if std::fs::write(&dest, &bytes).is_err() {
            // An inbox we cannot write to: the user still gets their path as text.
            return None;
        }
        out.push(dest.to_string_lossy().into_owned());
    }
    Some(out)
}

fn hex16(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::new();
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The placeholder the chat box shows for image `n`.
pub fn image_token(n: usize) -> String {
    format!("[Image #{n}]")
}

/// The number for the next drop: one above the highest still held.
pub fn next_image_number(images: &BTreeMap<usize, String>) -> usize {
    images.keys().next_back().map_or(1, |n| n + 1)
}

/// The message the harness gets: the text as typed, `[Image #n]` tokens and
/// all, then one `[attached: <path>]` line per token still in it, in number
/// order. A token the user deleted attaches nothing.
pub fn with_attached_images(text: &str, images: &BTreeMap<usize, String>) -> String {
    let lines: Vec<String> = images
        .iter()
        .filter(|(n, _)| text.contains(&image_token(**n)))
        .map(|(_, path)| format!("[attached: {path}]"))
        .collect();
    if lines.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n\n{}", lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn map(entries: &[(usize, &str)]) -> BTreeMap<usize, String> {
        entries
            .iter()
            .map(|(n, p)| (*n, (*p).to_string()))
            .collect()
    }

    // ------------------------------------------------------------- splitting

    #[test]
    fn terminal_app_backslash_escaped_path_with_its_trailing_space() {
        assert_eq!(
            split_dropped_paths("/Users/me/Desktop/Screenshot\\ 2026-10-30\\ at\\ 15.01.02.png "),
            Some(vec![
                "/Users/me/Desktop/Screenshot 2026-10-30 at 15.01.02.png".to_string()
            ])
        );
    }

    #[test]
    fn a_12_hour_screenshot_name_keeps_its_u202f() {
        assert_eq!(
            split_dropped_paths("/Users/me/Screenshot\\ 2026-10-30\\ at\\ 3.01.02\u{202f}PM.png "),
            Some(vec![
                "/Users/me/Screenshot 2026-10-30 at 3.01.02\u{202f}PM.png".to_string()
            ])
        );
    }

    #[test]
    fn several_files_dropped_at_once() {
        assert_eq!(
            split_dropped_paths("/a/one.png /b/two\\ 2.jpg "),
            Some(vec!["/a/one.png".to_string(), "/b/two 2.jpg".to_string()])
        );
    }

    #[test]
    fn quoted_paths_single_and_double() {
        assert_eq!(
            split_dropped_paths("'/a/my shot.png' \"/b/it's.gif\""),
            Some(vec![
                "/a/my shot.png".to_string(),
                "/b/it's.gif".to_string()
            ])
        );
    }

    #[test]
    fn windows_drive_paths_keep_their_backslashes() {
        assert_eq!(
            split_dropped_paths("C:\\Users\\me\\shot.png"),
            Some(vec!["C:\\Users\\me\\shot.png".to_string()])
        );
        assert_eq!(
            split_dropped_paths("\"C:\\Users\\me\\my shot.png\""),
            Some(vec!["C:\\Users\\me\\my shot.png".to_string()])
        );
    }

    #[test]
    fn tilde_is_the_home_directory() {
        let home = home_dir();
        assert_eq!(
            split_dropped_paths("~/Desktop/a.png"),
            Some(vec![join_path(&home, "Desktop/a.png")])
        );
        // Node's `path.join` normalises: repeated separators, `.`, `..` and a
        // leading separator in the remainder all resolve under the home dir.
        assert_eq!(
            split_dropped_paths("~//x.png"),
            Some(vec![join_path(&home, "x.png")])
        );
        assert_eq!(
            split_dropped_paths("~/a/../b.png"),
            Some(vec![join_path(&home, "b.png")])
        );
        assert_eq!(
            split_dropped_paths("~/a//b.png"),
            Some(vec![join_path(&home, "a/b.png")])
        );
        assert_eq!(
            split_dropped_paths("~/./a.png"),
            Some(vec![join_path(&home, "a.png")])
        );
        assert_eq!(
            split_dropped_paths("~/\u{e9}/../x.png"),
            Some(vec![join_path(&home, "x.png")])
        );
        assert_eq!(
            split_dropped_paths("~/\\/x"),
            Some(vec![join_path(&home, "x")])
        );
    }

    #[test]
    fn a_trailing_separator_survives_join_like_node() {
        let home = home_dir();
        // Node keeps the trailing slash: path.posix.join('/home/u', 'x.png/')
        // is '/home/u/x.png/', and statSync on it throws ENOTDIR so the drop
        // stays text — the stripped path would attach the image instead.
        assert_eq!(
            split_dropped_paths("~/x.png/"),
            Some(vec![join_path(&home, "x.png/")])
        );
        if !cfg!(windows) {
            assert_eq!(join_path("/home/u", "x.png/"), "/home/u/x.png/");
            assert_eq!(join_path("/home/u", "a//"), "/home/u/a/");
            assert_eq!(join_path("/home/u", "a/./"), "/home/u/a/");
            assert_eq!(join_path("/home/u", "../"), "/home/");
            assert_eq!(join_path("/home/u", "/"), "/home/u/");
            // An empty remainder gets no slash: `~/` is the home dir itself.
            assert_eq!(join_path("/home/u", ""), "/home/u");
        }
    }

    #[test]
    fn a_trailing_separator_does_not_hide_the_extension() {
        assert_eq!(extname("/a/x.png/"), ".png");
        assert_eq!(extname("/a/x.png//"), ".png");
        assert!(is_droppable_image("/a/x.png/"));
        assert!(is_droppable_image("/a/x.png//"));
        assert!(!is_droppable_image("/a/x.png/."));
        assert_eq!(extname("/"), "");
    }

    #[test]
    fn anything_that_is_not_only_absolute_paths_is_not_a_drop() {
        for chunk in [
            "",
            "   ",
            "hello world",
            "see /a/one.png",
            "/a/one.png and more",
            "relative/one.png",
            "'/a/unterminated.png",
            "'/a/one.png'x",
        ] {
            assert_eq!(split_dropped_paths(chunk), None, "{chunk:?}");
        }
    }

    // -------------------------------------------------------------- stashing

    #[test]
    fn copies_each_image_into_the_inbox_by_content_hash_in_drop_order() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("inbox").join("cli_tui_lab");
        let a = root.join("Desk top").join("Shot A.PNG");
        let b = root.join("b.jpeg");
        fs::create_dir(root.join("Desk top")).unwrap();
        fs::write(&a, "png-bytes").unwrap();
        fs::write(&b, "jpeg-bytes").unwrap();
        // As the terminal types it: Terminal.app escapes the space, Windows
        // Terminal quotes the path.
        let a_s = a.to_string_lossy().into_owned();
        let b_s = b.to_string_lossy().into_owned();
        let typed = if cfg!(windows) {
            format!("\"{a_s}\"")
        } else {
            a_s.replace(' ', "\\ ")
        };
        let chunk = format!("{typed} {b_s} ");
        let inbox_s = inbox.to_string_lossy().into_owned();
        let stashed = stash_dropped_images(&chunk, &inbox_s).unwrap();
        assert_eq!(stashed.len(), 2);
        assert!(stashed[0].starts_with(&inbox_s));
        assert!(stashed[0].ends_with(".png"));
        assert!(stashed[1].ends_with(".jpeg"));
        let name0 = PathBuf::from(&stashed[0])
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let stem0 = name0.trim_end_matches(".png");
        assert_eq!(stem0.len(), 16);
        assert!(stem0
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(fs::read_to_string(&stashed[0]).unwrap(), "png-bytes");
        assert_eq!(fs::read_to_string(&stashed[1]).unwrap(), "jpeg-bytes");
    }

    #[test]
    fn the_copy_outlives_the_original() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("inbox");
        let shot = root.join("Screenshot.png");
        fs::write(&shot, "pixels").unwrap();
        let copy = stash_dropped_images(&shot.to_string_lossy(), &inbox.to_string_lossy()).unwrap();
        fs::remove_file(&shot).unwrap();
        assert_eq!(fs::read_to_string(&copy[0]).unwrap(), "pixels");
    }

    #[test]
    fn dropping_the_same_image_twice_writes_one_file() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("inbox");
        let shot = root.join("a.png");
        fs::write(&shot, "same").unwrap();
        let first =
            stash_dropped_images(&shot.to_string_lossy(), &inbox.to_string_lossy()).unwrap();
        let second =
            stash_dropped_images(&shot.to_string_lossy(), &inbox.to_string_lossy()).unwrap();
        assert_eq!(second, first);
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), 1);
    }

    #[test]
    fn not_all_images_or_not_all_there_is_plain_text_and_nothing_written() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("inbox");
        let png = root.join("a.png");
        let txt = root.join("notes.txt");
        let empty = root.join("empty.png");
        let folder = root.join("folder.png");
        let big = root.join("big.png");
        fs::write(&png, "x").unwrap();
        fs::write(&txt, "x").unwrap();
        fs::write(&empty, "").unwrap();
        fs::create_dir(&folder).unwrap();
        let f = fs::File::create(&big).unwrap();
        f.set_len(MAX_DROPPED_IMAGE_BYTES + 1).unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let inbox_s = s(&inbox);
        for chunk in [
            s(&txt),
            format!("{} {}", s(&png), s(&txt)),
            format!("{} {}", s(&png), s(&root.join("missing.png"))),
            s(&empty),
            s(&folder),
            s(&big),
            "hello".to_string(),
        ] {
            assert_eq!(stash_dropped_images(&chunk, &inbox_s), None, "{chunk}");
        }
        assert!(!inbox.exists());
    }

    #[test]
    fn an_image_exactly_at_the_cap_is_accepted() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("inbox");
        let at_cap = root.join("cap.webp");
        let f = fs::File::create(&at_cap).unwrap();
        f.set_len(MAX_DROPPED_IMAGE_BYTES).unwrap();
        let stashed =
            stash_dropped_images(&at_cap.to_string_lossy(), &inbox.to_string_lossy()).unwrap();
        assert_eq!(stashed.len(), 1);
    }

    // ------------------------------------------------- tokens and the message

    #[test]
    fn numbers_continue_above_the_highest_held() {
        assert_eq!(next_image_number(&BTreeMap::new()), 1);
        assert_eq!(next_image_number(&map(&[(1, "/a"), (3, "/c")])), 4);
    }

    #[test]
    fn one_attached_line_per_token_still_in_the_text_in_number_order() {
        let images = map(&[(2, "/inbox/b.png"), (1, "/inbox/a.png")]);
        assert_eq!(
            with_attached_images(
                &format!("compare {} with {}", image_token(2), image_token(1)),
                &images
            ),
            "compare [Image #2] with [Image #1]\n\n[attached: /inbox/a.png]\n[attached: /inbox/b.png]"
        );
    }

    #[test]
    fn a_deleted_token_attaches_nothing_and_no_images_leaves_the_text_alone() {
        let images = map(&[(1, "/inbox/a.png"), (10, "/inbox/j.png")]);
        // `[Image #10]` must not count as `[Image #1]`.
        assert_eq!(
            with_attached_images("look at [Image #10]", &images),
            "look at [Image #10]\n\n[attached: /inbox/j.png]"
        );
        assert_eq!(with_attached_images("never mind", &images), "never mind");
        assert_eq!(with_attached_images("plain", &BTreeMap::new()), "plain");
    }
}

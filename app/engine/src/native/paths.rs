//! Tool path arguments (pi `core/tools/path-utils.ts` + `utils/paths.ts`).

use std::path::{Component, Path, PathBuf};

fn is_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\u{A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// `normalizeWindowsShellPath`: `/c/x`, `/mnt/c/x` and `/cygdrive/c/x` as Git
/// Bash and WSL write them become `C:\x`.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_shell_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    if rest.starts_with('/') || path.contains('\\') {
        return None;
    }
    let rest = rest
        .strip_prefix("mnt/")
        .or_else(|| rest.strip_prefix("cygdrive/"))
        .unwrap_or(rest);
    let (drive, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let mut chars = drive.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next().is_some() {
        return None;
    }
    Some(format!(
        "{}:\\{}",
        letter.to_ascii_uppercase(),
        tail.replace('/', "\\")
    ))
}

/// Lexical `path.resolve`: `.` and `..` removed without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `resolveToCwd`: the absolute path a tool argument names. Exotic spaces are
/// plain spaces, a leading `@` is dropped, `~` is the home and `file://` works.
pub fn resolve_to_cwd(arg: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let spaced: String = arg
        .chars()
        .map(|c| if is_unicode_space(c) { ' ' } else { c })
        .collect();
    let text = spaced.strip_prefix('@').unwrap_or(&spaced).to_string();
    #[cfg(windows)]
    let text = windows_shell_path(&text).unwrap_or(text);
    if let Some(home) = home {
        if text == "~" {
            return home.to_path_buf();
        }
        let rest = text
            .strip_prefix("~/")
            .or_else(|| text.strip_prefix("~\\").filter(|_| cfg!(windows)));
        if let Some(rest) = rest {
            return normalize(&home.join(rest));
        }
    }
    if text.starts_with("file://") {
        if let Some(p) = url::Url::parse(&text)
            .ok()
            .and_then(|u| u.to_file_path().ok())
        {
            return normalize(&p);
        }
    }
    normalize(&cwd.join(text))
}

/// `resolveReadPath`: [`resolve_to_cwd`], then the spellings macOS stores a
/// screenshot's name under when the plain one does not exist.
pub fn resolve_read_path(arg: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let resolved = resolve_to_cwd(arg, cwd, home);
    if resolved.exists() {
        return resolved;
    }
    let Some(text) = resolved.to_str() else {
        return resolved;
    };
    let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
        .normalize(text)
        .into_owned();
    let curly = |s: &str| s.replace('\'', "\u{2019}");
    [narrow_am_pm(text), nfd.clone(), curly(text), curly(&nfd)]
        .into_iter()
        .filter(|v| v != text)
        .map(PathBuf::from)
        .find(|p| p.exists())
        .unwrap_or(resolved)
}

/// ` AM.` / ` PM.` with the narrow no-break space macOS writes before it.
fn narrow_am_pm(path: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i) (AM|PM)\.").expect("static pattern"))
        .replace_all(path, "\u{202F}$1.")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(arg: &str) -> PathBuf {
        resolve_to_cwd(arg, Path::new("/w/d"), Some(Path::new("/home/a")))
    }

    #[cfg(unix)]
    #[test]
    fn resolves_the_forms_models_write() {
        assert_eq!(at("a/./b/../c"), Path::new("/w/d/a/c"));
        assert_eq!(at("@x.md"), Path::new("/w/d/x.md"));
        assert_eq!(at("~"), Path::new("/home/a"));
        assert_eq!(at("~/n.md"), Path::new("/home/a/n.md"));
        assert_eq!(at("/../../etc"), Path::new("/etc"));
        assert_eq!(at("my\u{202F}file"), Path::new("/w/d/my file"));
        assert_eq!(at("file:///tmp/a%20b"), Path::new("/tmp/a b"));
    }

    #[test]
    fn windows_drive_paths_from_a_posix_shell() {
        assert_eq!(windows_shell_path("/c/x/y").as_deref(), Some("C:\\x\\y"));
        assert_eq!(windows_shell_path("/mnt/d").as_deref(), Some("D:\\"));
        assert_eq!(windows_shell_path("/tmp/x"), None);
        assert_eq!(windows_shell_path("//c/x"), None);
    }

    #[test]
    fn finds_a_mac_screenshot_by_its_typed_name() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Shot at 9.41\u{202F}AM.png");
        std::fs::write(&real, b"x").unwrap();
        assert_eq!(
            resolve_read_path("Shot at 9.41 AM.png", dir.path(), None),
            real
        );
        let quoted = dir.path().join("Capture d\u{2019}ecran.png");
        std::fs::write(&quoted, b"x").unwrap();
        assert_eq!(
            resolve_read_path("Capture d'ecran.png", dir.path(), None),
            quoted
        );
        assert_eq!(
            resolve_read_path("nope", dir.path(), None),
            dir.path().join("nope")
        );
    }
}

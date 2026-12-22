//! Persona archive (`src/lib/personaArchive.ts`), ported for R7 (#861).
//!
//! Moves a persona directory into a sibling `personas-archive/` so it is not
//! lost when a new persona of the same name is created. Archived entries are
//! timestamped so multiple snapshots of the same name coexist:
//!
//! ```text
//! personasDir/<name>/ -> personasDir/../personas-archive/<name>-<ISO>/
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::js;

/// `ArchivedPersona`.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchivedPersona {
    /// The original persona name (e.g. "phantom").
    pub name: String,
    /// Epoch milliseconds parsed from the archive directory name.
    pub archived_at: f64,
    /// Path to the archive directory.
    pub dir: PathBuf,
    /// The basename of the archive directory ("<name>-2026-05-01T15-00-00-000Z").
    pub archive_name: String,
}

#[derive(Debug)]
pub enum ArchiveError {
    /// `persona '<name>' does not exist at <src>`
    NotFound {
        name: String,
        src: PathBuf,
    },
    Io(io::Error),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::NotFound { name, src } => {
                write!(f, "persona '{name}' does not exist at {}", src.display())
            }
            ArchiveError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl From<io::Error> for ArchiveError {
    fn from(e: io::Error) -> Self {
        ArchiveError::Io(e)
    }
}

/// `archivesDir(personasDir)`: `dirname(personasDir)/personas-archive`.
pub fn archives_dir(personas_dir: &Path) -> PathBuf {
    personas_dir
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("personas-archive")
}

/// Move `personas_dir/<name>/` into the archive. Returns the new location.
pub fn archive_persona(personas_dir: &Path, name: &str) -> Result<ArchivedPersona, ArchiveError> {
    archive_persona_at(personas_dir, name, js::now_ms())
}

/// `archivePersona` with an injectable clock (tests).
pub fn archive_persona_at(
    personas_dir: &Path,
    name: &str,
    now_ms: f64,
) -> Result<ArchivedPersona, ArchiveError> {
    let src = personas_dir.join(name);
    if !src.exists() {
        return Err(ArchiveError::NotFound {
            name: name.to_string(),
            src,
        });
    }
    // `ts.toISOString().replace(/[:.]/g, "-")`
    let stamp = js::iso(now_ms).replace([':', '.'], "-");
    let base_name = format!("{name}-{stamp}");
    let archive_root = archives_dir(personas_dir);
    std::fs::create_dir_all(&archive_root)?;

    // Same-millisecond collisions get a numeric suffix.
    let mut archive_name = base_name.clone();
    let mut dst = archive_root.join(&archive_name);
    let mut suffix = 1;
    while dst.exists() {
        archive_name = format!("{base_name}-{suffix}");
        dst = archive_root.join(&archive_name);
        suffix += 1;
    }
    std::fs::rename(&src, &dst)?;
    Ok(ArchivedPersona {
        name: name.to_string(),
        archived_at: now_ms,
        dir: dst,
        archive_name,
    })
}

/// List archives newest-first. Returns `[]` if the archive dir doesn't exist.
pub fn list_archives(personas_dir: &Path) -> io::Result<Vec<ArchivedPersona>> {
    let dir = archives_dir(personas_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let Some((name, archived_at)) = parse_archive_name(&entry_name) else {
            continue;
        };
        out.push(ArchivedPersona {
            name,
            archived_at,
            dir: dir.join(&entry_name),
            archive_name: entry_name,
        });
    }
    // JS sort is stable; newest first.
    out.sort_by(|a, b| b.archived_at.total_cmp(&a.archived_at));
    Ok(out)
}

/// Restore an archived persona into `personas_dir/<as_name>/`. If a persona by
/// that name already exists, it is archived first.
pub fn restore_archive(
    personas_dir: &Path,
    archive: &ArchivedPersona,
    as_name: &str,
) -> Result<(), ArchiveError> {
    let dst = personas_dir.join(as_name);
    if dst.exists() {
        archive_persona(personas_dir, as_name)?;
    }
    copy_dir_recursive(&archive.dir, &dst)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

// ASCII digits only: JS `\d` is `[0-9]`, while the `regex` crate's `\d` is
// `\p{Nd}`. A non-ASCII digit match would then slice the stamp inside a
// multi-byte character below and panic where `parseArchiveName` returns null.
static ARCHIVE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(.+)-([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}-[0-9]{2}-[0-9]{2}-[0-9]{3}Z)(?:-[0-9]+)?$",
    )
    .unwrap()
});

/// `parseArchiveName`: `"<name>-<YYYY-MM-DDTHH-MM-SS-mmmZ>"` with an optional
/// `"-<n>"` collision suffix. Returns `(name, archivedAt ms)`.
fn parse_archive_name(name: &str) -> Option<(String, f64)> {
    let caps = ARCHIVE_NAME_RE.captures(name)?;
    let persona = caps.get(1)?.as_str().to_string();
    let stamp = caps.get(2)?.as_str();
    // "2026-05-01T15-00-00-000Z" -> "2026-05-01T15:00:00.000Z"
    let iso_like = format!(
        "{}:{}:{}.{}",
        &stamp[..13],
        &stamp[14..16],
        &stamp[17..19],
        &stamp[20..]
    );
    let ms = js::parse_iso(&iso_like)?;
    if ms.is_nan() {
        return None;
    }
    Some((persona, ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let work = tempfile::tempdir().unwrap();
        let personas = work.path().join("personas");
        std::fs::create_dir_all(&personas).unwrap();
        (work, personas)
    }

    fn make_persona(personas: &Path, name: &str, content: &str) {
        let dir = personas.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("BOOT.md"), content).unwrap();
    }

    #[test]
    fn archives_dir_is_sibling_of_personas_dir() {
        let (work, personas) = setup();
        assert_eq!(
            archives_dir(&personas),
            work.path().join("personas-archive")
        );
    }

    #[test]
    fn archive_moves_persona_dir_into_archive() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "# kai");
        let r = archive_persona(&personas, "kai").unwrap();
        assert!(!personas.join("kai").exists());
        assert!(r.dir.exists());
        assert_eq!(r.dir, archives_dir(&personas).join(&r.archive_name));
        assert!(r.archive_name.starts_with("kai-"));
        assert_eq!(
            std::fs::read_to_string(r.dir.join("BOOT.md")).unwrap(),
            "# kai"
        );
        assert_eq!(r.name, "kai");
    }

    #[test]
    fn archive_errors_when_persona_does_not_exist() {
        let (_work, personas) = setup();
        let err = archive_persona(&personas, "nope").unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(matches!(err, ArchiveError::NotFound { .. }));
    }

    #[test]
    fn same_millisecond_collisions_get_a_numeric_suffix() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "one");
        let a = archive_persona_at(&personas, "kai", 1_777_647_600_000.0).unwrap();
        make_persona(&personas, "kai", "two");
        let b = archive_persona_at(&personas, "kai", 1_777_647_600_000.0).unwrap();
        assert_eq!(a.archive_name, "kai-2026-05-01T15-00-00-000Z");
        assert_eq!(b.archive_name, "kai-2026-05-01T15-00-00-000Z-1");
        assert!(a.dir.exists() && b.dir.exists());
    }

    #[test]
    fn list_returns_empty_when_archive_dir_missing() {
        let (_work, personas) = setup();
        assert_eq!(list_archives(&personas).unwrap(), Vec::new());
    }

    #[test]
    fn list_is_newest_first_and_skips_unparseable_dirs() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "v1");
        let a = archive_persona_at(&personas, "kai", 1_777_647_600_000.0).unwrap();
        make_persona(&personas, "kai", "v2");
        let b = archive_persona_at(&personas, "kai", 1_777_647_600_005.0).unwrap();
        std::fs::create_dir_all(archives_dir(&personas).join("not-an-archive")).unwrap();
        let list = list_archives(&personas).unwrap();
        assert_eq!(
            list.iter()
                .map(|x| x.archive_name.clone())
                .collect::<Vec<_>>(),
            vec![b.archive_name.clone(), a.archive_name.clone()]
        );
        let parsed = &list[1];
        assert_eq!(parsed.name, "kai");
        assert_eq!(parsed.archived_at, 1_777_647_600_000.0);
        assert_eq!(parsed.dir, archives_dir(&personas).join(&a.archive_name));
    }

    #[test]
    fn suffix_does_not_change_the_parsed_timestamp() {
        let (name, ms) = parse_archive_name("kai-2026-05-01T15-00-00-000Z-2").unwrap();
        assert_eq!(name, "kai");
        assert_eq!(ms, 1_777_647_600_000.0);
        assert_eq!(
            parse_archive_name("kai-2026-99-01T15-00-00-000Z"),
            None,
            "an invalid date is NaN in JS"
        );
    }

    #[test]
    fn restore_copies_into_personas_dir() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "# kai");
        let a = archive_persona(&personas, "kai").unwrap();
        restore_archive(&personas, &a, "kai").unwrap();
        assert!(personas.join("kai").join("BOOT.md").exists());
    }

    #[test]
    fn restore_auto_archives_an_existing_persona_at_the_target_name() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "old");
        let a = archive_persona(&personas, "kai").unwrap();
        make_persona(&personas, "kai", "newer");
        restore_archive(&personas, &a, "kai").unwrap();
        assert_eq!(
            std::fs::read_to_string(personas.join("kai").join("BOOT.md")).unwrap(),
            "old"
        );
        assert_eq!(list_archives(&personas).unwrap().len(), 2);
    }

    #[test]
    fn restore_can_target_a_different_name() {
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "# kai");
        let a = archive_persona(&personas, "kai").unwrap();
        restore_archive(&personas, &a, "kai-clone").unwrap();
        assert!(personas.join("kai-clone").join("BOOT.md").exists());
    }

    #[test]
    fn non_ascii_digits_do_not_parse_as_an_archive_name() {
        // JS `\d` is ASCII: a stamp written with Arabic-Indic or Devanagari
        // digits is not an archive name and must be skipped, not sliced.
        assert!(parse_archive_name("kai-٢٠٢٦-٠٥-٠١T١٥-٠٠-٠٠-٠٠Z").is_none());
        assert!(parse_archive_name("kai-२०२६-०५-०१T१५-००-००-००Z").is_none());
        assert!(parse_archive_name("kai-٢٠٢٦-05-01T15-00-00-000Z").is_none());
        let (_work, personas) = setup();
        make_persona(&personas, "kai", "# kai");
        let a = archive_persona(&personas, "kai").unwrap();
        let odd = archives_dir(&personas).join("kai-٢٠٢٦-٠٥-٠١T١٥-٠٠-٠٠-٠٠Z");
        std::fs::create_dir_all(&odd).unwrap();
        let list = list_archives(&personas).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].archive_name, a.archive_name);
    }
}

//! Pasting files and screenshots into the composer.
//!
//! Electron (Chromium) hands a paste event the clipboard's image and copied
//! files as `DataTransfer` file items, and the PWA's paste handler attaches
//! them. WebKitGTK gives the page neither, so on Linux the shell reads the
//! clipboard natively (GTK, on the main thread) and api.js re-dispatches the
//! paste with real `File`s. WKWebView and WebView2 already expose them, so
//! this path is Linux-only.
//!
//! The page never names a path: the shell reads the clipboard itself, offers
//! what it found under random ids, and serves only those ids, once each.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::Serialize;
use url::Url;

/// Per file. The PWA's own ceiling is 50 MB (composer-attachments.ts) and it
/// tells the person when a file is over; past this the shell does not even
/// read it into memory.
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Files per paste. The composer takes 5 at a time and says so past that.
pub const MAX_FILES: usize = 10;

/// One pasteable file, as the page sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offered {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub mime: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

/// What the native clipboard held at paste time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Uris(Vec<String>),
    Png(Vec<u8>),
    Nothing,
}

/// The current offer. A new paste replaces it; each id is served once.
#[derive(Default)]
pub struct Offer {
    sources: HashMap<String, Source>,
}

impl Offer {
    /// Replace the offer with what `content` holds. `id` makes the ids
    /// (random in the app, fixed in tests); `now` names a pasted image.
    pub fn replace(
        &mut self,
        content: Content,
        mut id: impl FnMut() -> String,
        now: &str,
    ) -> Vec<Offered> {
        self.sources.clear();
        let mut offered = Vec::new();
        match content {
            Content::Nothing => {}
            Content::Png(bytes) => {
                if (bytes.len() as u64) <= MAX_FILE_BYTES && !bytes.is_empty() {
                    let entry = Offered {
                        id: id(),
                        name: screenshot_name(now),
                        mime: "image/png".into(),
                        size: bytes.len() as u64,
                    };
                    self.sources.insert(entry.id.clone(), Source::Bytes(bytes));
                    offered.push(entry);
                }
            }
            Content::Uris(uris) => {
                for path in local_files(&uris) {
                    if offered.len() == MAX_FILES {
                        break;
                    }
                    let Ok(meta) = std::fs::metadata(&path) else {
                        continue;
                    };
                    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
                        continue;
                    }
                    let name = match path.file_name() {
                        Some(name) => name.to_string_lossy().into_owned(),
                        None => continue,
                    };
                    let entry = Offered {
                        id: id(),
                        mime: mime_for(&path).into(),
                        name,
                        size: meta.len(),
                    };
                    self.sources.insert(entry.id.clone(), Source::Path(path));
                    offered.push(entry);
                }
            }
        }
        offered
    }

    /// The bytes behind an offered id, once. None for an unknown id.
    pub fn take(&mut self, id: &str) -> Option<std::io::Result<Vec<u8>>> {
        Some(match self.sources.remove(id)? {
            Source::Bytes(bytes) => Ok(bytes),
            Source::Path(path) => read_capped(&path),
        })
    }
}

/// The file may have grown since it was offered; never read past the cap.
fn read_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(std::io::Error::other("file grew past the paste limit"));
    }
    Ok(bytes)
}

/// Local file paths from a text/uri-list, in order, without duplicates.
/// Anything that is not a `file://` URL on this machine is ignored.
pub fn local_files(uris: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in uris {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let Ok(url) = Url::parse(raw) else { continue };
        if url.scheme() != "file" {
            continue;
        }
        if !matches!(url.host_str(), None | Some("") | Some("localhost")) {
            continue;
        }
        let Ok(path) = url.to_file_path() else {
            continue;
        };
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// `Screenshot 2026-12-18 at 10.15.42.png`, like the OS names its own. The
/// page supplies the local time stamp; anything odd in it is dropped.
pub fn screenshot_name(stamp: &str) -> String {
    let stamp: String = stamp
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-'))
        .take(40)
        .collect();
    let stamp = stamp.trim();
    if stamp.is_empty() {
        "Screenshot.png".into()
    } else {
        format!("Screenshot {stamp}.png")
    }
}

/// The type the composer sorts on (photo / video / audio / document). An
/// unknown extension is a plain document.
pub fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("id{n}")
        }
    }

    #[test]
    fn uri_list_keeps_local_files_only() {
        let uris: Vec<String> = [
            "# comment",
            "file:///home/a/My%20Shot.png",
            "file://localhost/tmp/x.pdf",
            "file://otherhost/tmp/y.pdf",
            "https://example.com/z.png",
            "file:///home/a/My%20Shot.png",
            "",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            local_files(&uris),
            vec![
                PathBuf::from("/home/a/My Shot.png"),
                PathBuf::from("/tmp/x.pdf")
            ]
        );
    }

    #[test]
    fn image_is_offered_once_as_png() {
        let mut offer = Offer::default();
        let got = offer.replace(Content::Png(vec![1, 2, 3]), ids(), "2026-12-18 at 10.15.42");
        assert_eq!(
            got,
            vec![Offered {
                id: "id1".into(),
                name: "Screenshot 2026-12-18 at 10.15.42.png".into(),
                mime: "image/png".into(),
                size: 3
            }]
        );
        assert_eq!(offer.take("id1").unwrap().unwrap(), vec![1, 2, 3]);
        assert!(offer.take("id1").is_none(), "served once");
        assert!(offer.take("nope").is_none());
    }

    #[test]
    fn files_skip_directories_missing_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("notes.PDF");
        std::fs::write(&small, b"hello").unwrap();
        let big = dir.path().join("big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        let uri = |p: &Path| Url::from_file_path(p).unwrap().to_string();
        let uris = vec![
            uri(dir.path()),
            uri(&dir.path().join("missing.txt")),
            uri(&big),
            uri(&small),
        ];
        let mut offer = Offer::default();
        let got = offer.replace(Content::Uris(uris), ids(), "t");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "notes.PDF");
        assert_eq!(got[0].mime, "application/pdf");
        assert_eq!(got[0].size, 5);
        assert_eq!(offer.take(&got[0].id).unwrap().unwrap(), b"hello");
    }

    #[test]
    fn a_new_paste_replaces_the_old_offer() {
        let mut offer = Offer::default();
        let first = offer.replace(Content::Png(vec![9]), ids(), "t");
        offer.replace(Content::Nothing, ids(), "t");
        assert!(offer.take(&first[0].id).is_none());
    }

    #[test]
    fn file_count_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let uris: Vec<String> = (0..MAX_FILES + 3)
            .map(|i| {
                let p = dir.path().join(format!("f{i}.txt"));
                std::fs::write(&p, b"x").unwrap();
                Url::from_file_path(&p).unwrap().to_string()
            })
            .collect();
        let mut offer = Offer::default();
        assert_eq!(
            offer.replace(Content::Uris(uris), ids(), "t").len(),
            MAX_FILES
        );
    }

    #[test]
    fn screenshot_stamp_is_sanitised() {
        assert_eq!(
            screenshot_name("2026-12-18 at 10.15.42"),
            "Screenshot 2026-12-18 at 10.15.42.png"
        );
        assert_eq!(
            screenshot_name("../../etc/passwd"),
            "Screenshot ....etcpasswd.png"
        );
        assert_eq!(screenshot_name("/\\"), "Screenshot.png");
    }

    #[test]
    fn empty_image_is_not_offered() {
        let mut offer = Offer::default();
        assert!(offer.replace(Content::Png(vec![]), ids(), "t").is_empty());
    }

    #[test]
    fn unknown_extension_is_a_document() {
        assert_eq!(mime_for(Path::new("/a/b.xyz")), "application/octet-stream");
        assert_eq!(mime_for(Path::new("/a/noext")), "application/octet-stream");
        assert_eq!(mime_for(Path::new("/a/clip.MOV")), "video/quicktime");
    }
}

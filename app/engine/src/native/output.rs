//! Bounded buffering of a command's output (pi `core/tools/output-accumulator.ts`
//! and `utils/output-files.ts`): a decoded tail for the model, and the raw
//! bytes in a private temp file once there is more than the model may see.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::truncate::{
    format_size, tail_bytes, truncate_tail, TruncatedBy, Truncation, DEFAULT_MAX_BYTES,
    DEFAULT_MAX_LINES,
};

/// Decoded text kept for the tail; trimmed when it doubles.
const ROLLING_BYTES: usize = DEFAULT_MAX_BYTES * 2;

/// A streaming, lossy UTF-8 decoder (`TextDecoder`).
#[derive(Default)]
struct Decoder {
    held: Vec<u8>,
}

impl Decoder {
    fn decode(&mut self, data: &[u8], last: bool) -> String {
        self.held.extend_from_slice(data);
        let mut keep = 0;
        if !last {
            // Hold back a character the next chunk may complete.
            if let Some(chunk) = self.held.utf8_chunks().last() {
                let bad = chunk.invalid();
                let incomplete = std::str::from_utf8(bad)
                    .err()
                    .is_some_and(|e| e.error_len().is_none());
                if incomplete {
                    keep = bad.len();
                }
            }
        }
        let rest = self.held.split_off(self.held.len() - keep);
        let text = String::from_utf8_lossy(&self.held).into_owned();
        self.held = rest;
        text
    }
}

/// Where the full output went.
enum Spill {
    None,
    Saved(PathBuf, std::fs::File),
    Failed(String),
}

pub struct Output {
    temp_dir: PathBuf,
    decoder: Decoder,
    raw: Vec<u8>,
    raw_total: usize,
    tail: String,
    tail_at_line_start: bool,
    decoded_total: usize,
    /// Newlines seen, and the size of the line after the last one.
    newlines: usize,
    open_line: usize,
    spill: Spill,
}

impl Output {
    pub fn new(temp_dir: &Path) -> Self {
        Output {
            temp_dir: temp_dir.to_path_buf(),
            decoder: Decoder::default(),
            raw: Vec::new(),
            raw_total: 0,
            tail: String::new(),
            tail_at_line_start: true,
            decoded_total: 0,
            newlines: 0,
            open_line: 0,
            spill: Spill::None,
        }
    }

    fn total_lines(&self) -> usize {
        self.newlines + usize::from(self.open_line > 0)
    }

    fn over_limit(&self) -> bool {
        self.raw_total > DEFAULT_MAX_BYTES
            || self.decoded_total > DEFAULT_MAX_BYTES
            || self.total_lines() > DEFAULT_MAX_LINES
    }

    pub fn append(&mut self, data: &[u8]) {
        self.raw_total += data.len();
        let text = self.decoder.decode(data, false);
        self.append_text(&text);
        self.raw.extend_from_slice(data);
        if self.over_limit() {
            self.flush();
        }
    }

    fn append_text(&mut self, text: &str) {
        self.decoded_total += text.len();
        self.tail.push_str(text);
        if self.tail.len() > ROLLING_BYTES * 2 {
            let start = self.tail.len() - tail_bytes(&self.tail, ROLLING_BYTES).len();
            self.tail_at_line_start = self.tail.as_bytes()[start - 1] == b'\n';
            self.tail.drain(..start);
        }
        match text.rfind('\n') {
            None => self.open_line += text.len(),
            Some(i) => {
                self.newlines += text.matches('\n').count();
                self.open_line = text.len() - i - 1;
            }
        }
    }

    /// Move the buffered raw bytes to the temp file, opening it the first time.
    fn flush(&mut self) {
        if let Spill::None = self.spill {
            self.spill = match create(&self.temp_dir) {
                Ok((path, file)) => Spill::Saved(path, file),
                Err(e) => Spill::Failed(e.to_string()),
            };
        }
        let raw = std::mem::take(&mut self.raw);
        if let Spill::Saved(path, file) = &mut self.spill {
            if let Err(e) = file.write_all(&raw) {
                // A partial file would pass for the full output.
                let _ = std::fs::remove_file(path);
                self.spill = Spill::Failed(e.to_string());
            }
        }
    }

    fn snapshot(&self) -> Truncation {
        let mut text = self.tail.as_str();
        if !self.tail_at_line_start {
            let clipped = text.split_once('\n').map_or(text, |(_, rest)| rest);
            if !crate::js::trim(clipped).is_empty() {
                text = clipped;
            }
        }
        let mut t = truncate_tail(text);
        t.total_lines = self.total_lines();
        if t.by.is_none() && self.decoded_total > DEFAULT_MAX_BYTES {
            t.by = Some(TruncatedBy::Bytes);
        } else if t.by.is_none() && t.total_lines > DEFAULT_MAX_LINES {
            t.by = Some(TruncatedBy::Lines);
        }
        t
    }

    /// The text the model reads: the tail, and where the rest is. `empty`
    /// stands in for a command that printed nothing. With it, whether some of
    /// the output was left out.
    pub fn finish(mut self, empty: &str) -> (String, bool) {
        let rest = self.decoder.decode(&[], true);
        self.append_text(&rest);
        if self.over_limit() {
            self.flush();
        }
        let t = self.snapshot();
        let mut text = if t.content.is_empty() {
            empty.to_string()
        } else {
            t.content.clone()
        };
        let Some(by) = t.by else {
            return (text, false);
        };
        let full = match &self.spill {
            Spill::Saved(path, _) => format!("Full output: {}", path.display()),
            Spill::Failed(e) => format!("Could not save the full output: {e}"),
            Spill::None => String::new(),
        };
        let (last, limit) = (t.total_lines, format_size(DEFAULT_MAX_BYTES));
        let first = last + 1 - t.output_lines;
        text += &if t.last_line_partial {
            let shown = format_size(t.output_bytes);
            let line = format_size(self.open_line);
            format!("\n\n[Showing last {shown} of line {first} (line is {line}). {full}]")
        } else if by == TruncatedBy::Lines {
            format!("\n\n[Showing lines {first}-{last} of {last}. {full}]")
        } else {
            format!("\n\n[Showing lines {first}-{last} of {last} ({limit} limit). {full}]")
        };
        (text, true)
    }
}

/// A new file only this user can read; never follows a planted link.
fn create(dir: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let path = dir.join(format!(
        "phantombot-bash-{:016x}.log",
        rand::random::<u64>()
    ));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let file = open.open(&path)?;
    Ok((path, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_between_chunks_is_one_character() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = Output::new(dir.path());
        for b in "a👩é".as_bytes() {
            o.append(&[*b]);
        }
        o.append(&[0xff, 0xe2]);
        assert_eq!(o.finish("").0, "a👩é\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn long_output_shows_the_tail_and_saves_everything() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = Output::new(dir.path());
        let mut all = String::new();
        for i in 0..60_000 {
            let line = format!("line {i}\n");
            o.append(line.as_bytes());
            all += &line;
        }
        let text = o.finish("").0;
        assert!(text.contains("\nline 59999"), "{}", &text[..40]);
        let (_, note) = text.split_once("\n\n[").unwrap();
        assert!(note.starts_with("Showing lines 58001-60000 of 60000. Full output: "));
        let path = note
            .rsplit("output: ")
            .next()
            .unwrap()
            .trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(path).unwrap(), all);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn an_unsaved_full_output_is_said_so() {
        let mut o = Output::new(Path::new("/nonexistent-dir"));
        o.append(&b"x\n".repeat(3000));
        assert!(o.finish("").0.contains("Could not save the full output: "));
    }

    #[test]
    fn one_over_long_line_shows_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = Output::new(dir.path());
        o.append(&b"x".repeat(400_000));
        let text = o.finish("").0;
        assert!(text.contains("[Showing last 50.0KB of line 1 (line is 390.6KB). Full output: "));
    }
}

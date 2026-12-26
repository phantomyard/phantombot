//! Tool-output truncation (pi `core/tools/truncate.ts`).
//!
//! Two independent limits, whichever is hit first: 2000 lines or 50KB. Never a
//! partial line, except the end of one over-long line in [`truncate_tail`].

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncation {
    pub content: String,
    /// None = not truncated.
    pub by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
}

/// `splitLinesForCounting`: a trailing newline does not open another line.
fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    content
        .strip_suffix('\n')
        .unwrap_or(content)
        .split('\n')
        .collect()
}

/// `formatSize`.
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn whole(content: &str, total_lines: usize) -> Truncation {
    Truncation {
        content: content.to_string(),
        by: None,
        total_lines,
        output_lines: total_lines,
        output_bytes: content.len(),
        last_line_partial: false,
        first_line_exceeds_limit: false,
    }
}

/// Keep the first lines that fit (`truncateHead`): file reads.
pub fn truncate_head(content: &str) -> Truncation {
    head(content, DEFAULT_MAX_LINES)
}

/// [`truncate_head`] without the line cap: listings, whose length is limited
/// already.
pub fn truncate_head_bytes(content: &str) -> Truncation {
    head(content, usize::MAX)
}

fn head(content: &str, max_lines: usize) -> Truncation {
    let lines = split_lines(content);
    let total_lines = lines.len();
    if total_lines <= max_lines && content.len() <= DEFAULT_MAX_BYTES {
        return whole(content, total_lines);
    }
    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut by = TruncatedBy::Lines;
    for (i, line) in lines.iter().take(max_lines).enumerate() {
        let size = line.len() + usize::from(i > 0);
        if bytes + size > DEFAULT_MAX_BYTES {
            by = TruncatedBy::Bytes;
            break;
        }
        out.push(line);
        bytes += size;
    }
    let content = out.join("\n");
    Truncation {
        by: Some(by),
        total_lines,
        output_lines: out.len(),
        output_bytes: content.len(),
        last_line_partial: false,
        first_line_exceeds_limit: lines[0].len() > DEFAULT_MAX_BYTES,
        content,
    }
}

/// Keep the last lines that fit (`truncateTail`): command output.
pub fn truncate_tail(content: &str) -> Truncation {
    let lines = split_lines(content);
    let total_lines = lines.len();
    if total_lines <= DEFAULT_MAX_LINES && content.len() <= DEFAULT_MAX_BYTES {
        return whole(content, total_lines);
    }
    let blank = |l: &&str| crate::js::trim(l).is_empty();
    // Collected last line first.
    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut by = TruncatedBy::Lines;
    let mut last_line_partial = false;
    for line in lines.iter().rev().take(DEFAULT_MAX_LINES) {
        let sep = usize::from(!out.is_empty());
        if bytes + line.len() + sep > DEFAULT_MAX_BYTES {
            by = TruncatedBy::Bytes;
            // Nothing but blank lines after this over-long one: show its end
            // rather than only the blank lines.
            let room = DEFAULT_MAX_BYTES.saturating_sub(bytes + sep);
            if out.is_empty() || (!blank(line) && out.iter().all(blank) && room > 0) {
                out.push(tail_bytes(line, room));
                last_line_partial = true;
            }
            break;
        }
        out.push(line);
        bytes += line.len() + sep;
    }
    out.reverse();
    let content = out.join("\n");
    Truncation {
        by: Some(by),
        total_lines,
        output_lines: out.len(),
        output_bytes: content.len(),
        last_line_partial,
        first_line_exceeds_limit: false,
        content,
    }
}

/// The last `max` bytes of `s`, starting on a character.
pub fn tail_bytes(s: &str, max: usize) -> &str {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_pi() {
        assert_eq!(format_size(1023), "1023B");
        assert_eq!(format_size(51_200), "50.0KB");
        assert_eq!(format_size(3 * 1024 * 1024 / 2), "1.5MB");
    }

    #[test]
    fn head_stops_at_the_line_limit_and_ignores_a_trailing_newline() {
        let text = "x\n".repeat(DEFAULT_MAX_LINES);
        assert_eq!(truncate_head(&text).by, None);
        let t = truncate_head(&format!("{text}last"));
        assert_eq!(t.by, Some(TruncatedBy::Lines));
        assert_eq!((t.output_lines, t.total_lines), (2000, 2001));
    }

    #[test]
    fn head_never_returns_part_of_a_line() {
        let t = truncate_head(&format!("{}\nb", "a".repeat(DEFAULT_MAX_BYTES + 1)));
        assert!(t.first_line_exceeds_limit);
        assert_eq!(t.content, "");
        let t = truncate_head(&format!("a\n{}", "b".repeat(DEFAULT_MAX_BYTES)));
        assert_eq!((t.content.as_str(), t.by), ("a", Some(TruncatedBy::Bytes)));
    }

    #[test]
    fn tail_keeps_the_end_of_one_over_long_line() {
        let t = truncate_tail(&format!("{}\n\n", "é".repeat(DEFAULT_MAX_BYTES)));
        assert!(t.last_line_partial);
        assert!(t.content.ends_with("é\n"));
        assert!(t.output_bytes <= DEFAULT_MAX_BYTES);
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let text: Vec<String> = (0..2500).map(|i| i.to_string()).collect();
        let t = truncate_tail(&text.join("\n"));
        assert!(t.content.starts_with("500\n") && t.content.ends_with("2499"));
        assert_eq!(t.by, Some(TruncatedBy::Lines));
    }
}

//! Tiny shared formatters for the chat-channel layer (`src/lib/format.ts`).
//!
//! Lives at the crate root so the truncation rule and the elapsed/uptime
//! formats stay consistent across `/status`, the long-turn placeholder and
//! any future UX surface — instead of being copy-pasted into each caller.
//! Dependency-free on purpose: every chat/CLI layer can pull it in.

/// `s.length` in UTF-16 code units (the JS string metric).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, end)` where `end` is a UTF-16 code-unit index. A cut through a
/// surrogate pair leaves a lone code unit, which both engines encode as
/// U+FFFD in UTF-8.
fn slice_utf16(s: &str, end: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(end).collect();
    String::from_utf16_lossy(&units)
}

/// Truncate a string to at most `max` characters, replacing the tail with a
/// single ellipsis when truncation is needed. Empty strings and strings
/// already within the budget are returned unchanged.
///
/// Mirrors `s.slice(0, max - 1) + "…"` including JS's negative-end slice
/// behaviour when `max < 1`.
pub fn truncate_line(s: &str, max: isize) -> String {
    let len = utf16_len(s);
    if (len as isize) <= max {
        return s.to_string();
    }
    let end = if max >= 1 {
        (max - 1) as usize
    } else {
        // JS `slice(0, k)` with k <= 0: a negative end counts from the tail.
        (len as isize + max - 1).max(0) as usize
    }
    .min(len);
    format!("{}…", slice_utf16(s, end))
}

/// Format a wall-clock duration in seconds as a short two-unit string. Used
/// by `/status` to show uptime and active-turn elapsed time.
///
///   45      → "45s"
///   65      → "1m 5s"
///   8_000   → "2h 13m"
///   90_000  → "1d 1h"
///
/// Whole seconds only: the TypeScript callers pass integer uptime/elapsed
/// values, and the minute/hour/day buckets are integer divisions.
pub fn format_elapsed_seconds(s: i64) -> String {
    if s < 60 {
        return format!("{s}s");
    }
    let m = s / 60;
    if m < 60 {
        return format!("{m}m {}s", s % 60);
    }
    let h = m / 60;
    if h < 24 {
        return format!("{h}h {}m", m % 60);
    }
    let d = h / 24;
    format!("{d}d {}h", h % 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_line_is_unchanged_when_within_budget() {
        assert_eq!(truncate_line("", 5), "");
        assert_eq!(truncate_line("hello", 5), "hello");
        assert_eq!(truncate_line("hi", 5), "hi");
    }

    #[test]
    fn truncate_line_replaces_the_tail_with_one_ellipsis() {
        assert_eq!(truncate_line("hello world", 8), "hello w…");
        assert_eq!(truncate_line("abcdef", 1), "…");
        assert_eq!(truncate_line("a", 0), "…");
    }

    #[test]
    fn truncate_line_counts_utf16_code_units_like_javascript() {
        // "😀" is 2 UTF-16 code units (1 char in Rust).
        assert_eq!(truncate_line("😀😀", 4), "😀😀");
        assert_eq!(truncate_line("😀😀", 3), "😀…");
        // max=2 cuts between the two surrogate halves of the first emoji.
        assert_eq!(truncate_line("😀😀", 2), "\u{FFFD}…");
        // Accented BMP chars count one unit each.
        assert_eq!(truncate_line("ééé", 2), "é…");
    }

    #[test]
    fn format_elapsed_seconds_buckets_like_the_typescript_helper() {
        assert_eq!(format_elapsed_seconds(0), "0s");
        assert_eq!(format_elapsed_seconds(45), "45s");
        assert_eq!(format_elapsed_seconds(59), "59s");
        assert_eq!(format_elapsed_seconds(60), "1m 0s");
        assert_eq!(format_elapsed_seconds(65), "1m 5s");
        assert_eq!(format_elapsed_seconds(3599), "59m 59s");
        assert_eq!(format_elapsed_seconds(3600), "1h 0m");
        assert_eq!(format_elapsed_seconds(8_000), "2h 13m");
        assert_eq!(format_elapsed_seconds(86_400), "1d 0h");
        assert_eq!(format_elapsed_seconds(90_000), "1d 1h");
    }
}

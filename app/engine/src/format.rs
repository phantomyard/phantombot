//! Tiny shared formatters for the chat-channel layer (`src/lib/format.ts`).
//!
//! The TS module lives beside the channels so `/status`, the long-turn
//! placeholder and every other surface truncate and format elapsed times the
//! same way instead of copy-pasting the rule. Both helpers are pure; the JS
//! `string.length`/`slice` semantics are UTF-16 code units, so the ports work
//! in UTF-16 units and never cut a surrogate pair in half.

/// `truncateLine(s, max)`: at most `max` UTF-16 code units, replacing the tail
/// with a single ellipsis when truncation is needed. Strings already within
/// the budget are returned unchanged.
///
/// JS does `s.slice(0, max - 1) + "…"`; a cut through a surrogate pair would
/// leave a lone high surrogate in JS, so the port drops the pair (the same
/// convention as `turn/tool_note.rs`). A non-positive `max` (no TS caller
/// passes one) yields just the ellipsis rather than JS's negative-index slice.
pub fn truncate_line(s: &str, max: usize) -> String {
    if js_len(s) <= max {
        return s.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    let mut out = take_utf16(s, max - 1);
    out.push('…');
    out
}

/// `formatElapsedSeconds(s)`: a wall-clock duration in seconds as a short
/// two-unit string — `45` → `45s`, `65` → `1m 5s`, `8000` → `2h 13m`,
/// `90000` → `1d 1h`.
///
/// Every interpolation is a JS template literal on a `number`, so each piece
/// is formatted with `String(n)` semantics ([`crate::js::number_string`]).
pub fn format_elapsed_seconds(s: f64) -> String {
    if s < 60.0 {
        return format!("{}s", js_number(s));
    }
    let m = (s / 60.0).floor();
    if m < 60.0 {
        return format!("{}m {}s", js_number(m), js_number(s % 60.0));
    }
    let h = (m / 60.0).floor();
    if h < 24.0 {
        return format!("{}h {}m", js_number(h), js_number(m % 60.0));
    }
    let d = (h / 24.0).floor();
    format!("{}d {}h", js_number(d), js_number(h % 24.0))
}

/// `String.prototype.length` (UTF-16 code units).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// First `max` UTF-16 code units of `s` (JS `.slice(0, max)`), never splitting
/// a surrogate pair.
fn take_utf16(s: &str, max: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > max {
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

/// `String(n)` for the template-literal interpolation.
fn js_number(n: f64) -> String {
    crate::js::number_string(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_strings_pass_through_untouched() {
        assert_eq!(truncate_line("", 10), "");
        assert_eq!(truncate_line("hello", 10), "hello");
        assert_eq!(truncate_line("hello", 5), "hello");
    }

    #[test]
    fn truncation_keeps_the_budget_and_appends_one_ellipsis() {
        assert_eq!(truncate_line("hello world", 8), "hello w…");
        assert_eq!(truncate_line("hello world", 6), "hello…");
        assert_eq!(truncate_line("hello", 1), "…");
        assert_eq!(truncate_line("hello", 0), "…");
        // The ellipsis is one UTF-16 unit, and the result is exactly `max`.
        let out = truncate_line("abcdefghij", 4);
        assert_eq!(out, "abc…");
        assert_eq!(out.encode_utf16().count(), 4);
    }

    #[test]
    fn counts_and_slices_in_utf16_units() {
        // An emoji is one char but two UTF-16 units, like JS `.length`.
        assert_eq!(truncate_line("ab😀cd", 6), "ab😀cd");
        assert_eq!(truncate_line("ab😀cd", 5), "ab😀…");
        // Cutting inside the pair drops it instead of leaving a lone surrogate
        // (JS would slice off the high surrogate and keep a lone half).
        assert_eq!(truncate_line("ab😀cd", 4), "ab…");
        assert_eq!(truncate_line("😀😀", 4), "😀😀");
        assert_eq!(truncate_line("😀😀", 3), "😀…");
        assert_eq!(truncate_line("😀😀", 2), "…");
    }

    #[test]
    fn elapsed_seconds_examples_from_the_module_doc() {
        assert_eq!(format_elapsed_seconds(45.0), "45s");
        assert_eq!(format_elapsed_seconds(65.0), "1m 5s");
        assert_eq!(format_elapsed_seconds(8_000.0), "2h 13m");
        assert_eq!(format_elapsed_seconds(90_000.0), "1d 1h");
    }

    #[test]
    fn elapsed_seconds_boundaries() {
        assert_eq!(format_elapsed_seconds(0.0), "0s");
        assert_eq!(format_elapsed_seconds(59.0), "59s");
        assert_eq!(format_elapsed_seconds(59.5), "59.5s");
        assert_eq!(format_elapsed_seconds(60.0), "1m 0s");
        assert_eq!(format_elapsed_seconds(119.0), "1m 59s");
        assert_eq!(format_elapsed_seconds(3_599.0), "59m 59s");
        assert_eq!(format_elapsed_seconds(3_600.0), "1h 0m");
        assert_eq!(format_elapsed_seconds(86_399.0), "23h 59m");
        assert_eq!(format_elapsed_seconds(86_400.0), "1d 0h");
        assert_eq!(format_elapsed_seconds(900_000.0), "10d 10h");
        // Fractional seconds keep the decimal in the low unit only.
        assert_eq!(format_elapsed_seconds(65.5), "1m 5.5s");
        assert_eq!(format_elapsed_seconds(7_200.5), "2h 0m");
    }

    #[test]
    fn elapsed_seconds_odd_numbers_follow_js_string_spelling() {
        // JS prints `-0` as `0`, `NaN` and `Infinity` by name.
        assert_eq!(format_elapsed_seconds(-0.0), "0s");
        assert_eq!(format_elapsed_seconds(-5.0), "-5s");
        assert_eq!(format_elapsed_seconds(f64::NAN), "NaNd NaNh");
        assert_eq!(format_elapsed_seconds(f64::INFINITY), "Infinityd NaNh");
        assert_eq!(format_elapsed_seconds(f64::NEG_INFINITY), "-Infinitys");
    }
}

//! Markdown → Telegram HTML (`src/channels/telegramFormat.ts`).
//!
//! The harness emits markdown; Telegram's Bot API `parse_mode: HTML` accepts
//! only a small whitelist of tags (`<b>`, `<i>`, `<s>`, `<a href>`, `<code>`,
//! `<pre>`, `<blockquote>`, `<tg-spoiler>`) and rejects anything else with a
//! 400. Headings are downgraded to `<b>`, tables are wrapped in `<pre>` so the
//! pipes line up, and horizontal rules are dropped.
//!
//! Literal "islands" (fenced code, inline code, links) are protected with
//! NUL/SOH placeholders before the inline transforms run, so the bold/italic
//! regexes never reach inside a code span. The sentinels are stripped from the
//! input up front and gone again before the function returns.
//!
//! ECMASCRIPT REGEX SEMANTICS: the patterns are ported verbatim, which means
//! JS `\s` (ECMAScript white space + line terminators — includes U+FEFF, excludes
//! U+0085), JS `\w` and `\d` (ASCII only) and JS `.` (anything but a line
//! terminator: `\n`, `\r`, U+2028, U+2029). Rust's `\s`/`\w`/`\d` are Unicode and
//! Rust's `.` excludes only `\n`, so each is spelled out below.

use std::cell::RefCell;
use std::sync::OnceLock;

use regex::{Captures, Regex};

const PH_OPEN: char = '\u{0}';
const PH_CLOSE: char = '\u{1}';

/// ECMAScript `\s`.
const WS: &str = r"[\t\n\x{0B}\x{0C}\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
/// ECMAScript `.` — excludes every LineTerminator, `\r` and the Unicode pair
/// included (Rust's `.` excludes only `\n`).
const DOT: &str = r"[^\n\r\x{2028}\x{2029}]";

fn fenced_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // JS `[\s\S]*?` matches every char including line terminators, so `(?s)`
    // with `.` is the exact equivalent here (not the JS-`.` class).
    R.get_or_init(|| Regex::new(r"(?s)```([a-zA-Z0-9_+\-]*)\n?(.*?)```").unwrap())
}

fn inline_code_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"`([^`\n]+?)`").unwrap())
}

fn link_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r#"\[([^\]]+)\]\(([^){WS_INSIDE}]+)(?:{WS}+"[^"]*")?\)"#
        ))
        .unwrap()
    })
}

fn table_row_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^{WS}*\|{DOT}+\|")).unwrap())
}

fn table_sep_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^{WS}*\|[{WS_INSIDE}\-:|]+\|")).unwrap())
}

fn heading_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^(#{{1,6}}){WS}+({DOT}+?){WS}*$")).unwrap())
}

fn blockquote_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^&gt;{WS}?({DOT}*)$")).unwrap())
}

fn strike_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"~~([^~]+)~~").unwrap())
}

fn bold_star_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\*\*([^*\n]+?)\*\*").unwrap())
}

fn placeholder_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!("{PH_OPEN}([0-9]+){PH_CLOSE}")).unwrap())
}

/// The `\s` characters as an inner character-class fragment (for `[\s\-:|]`).
const WS_INSIDE: &str = r"\t\n\x{0B}\x{0C}\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// Convert markdown into the HTML subset Telegram accepts.
pub fn markdown_to_telegram_html(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    // Defensively strip the sentinels from input.
    let mut text: String = input
        .chars()
        .filter(|c| *c != PH_OPEN && *c != PH_CLOSE)
        .collect();

    let protected: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let placeholder = |html: String| -> String {
        let mut spans = protected.borrow_mut();
        let i = spans.len();
        spans.push(html);
        format!("{PH_OPEN}{i}{PH_CLOSE}")
    };

    // 1. Fenced code blocks.
    text = fenced_re()
        .replace_all(&text, |c: &Captures| {
            let lang = &c[1];
            let escaped = escape_html(strip_trailing_newline(&c[2]));
            if lang.is_empty() {
                placeholder(format!("<pre>{escaped}</pre>"))
            } else {
                placeholder(format!(
                    "<pre><code class=\"language-{}\">{escaped}</code></pre>",
                    escape_html(lang)
                ))
            }
        })
        .into_owned();

    // 2. Inline code.
    text = inline_code_re()
        .replace_all(&text, |c: &Captures| {
            placeholder(format!("<code>{}</code>", escape_html(&c[1])))
        })
        .into_owned();

    // 3. Links.
    text = link_re()
        .replace_all(&text, |c: &Captures| {
            let label_html = apply_inline_transforms(&escape_html(&c[1]));
            placeholder(format!(
                "<a href=\"{}\">{label_html}</a>",
                escape_html_attr(&c[2])
            ))
        })
        .into_owned();

    // 3.5 Tables → <pre>.
    text = wrap_tables(&text, &placeholder);

    // 4. Escape the remaining literal text.
    text = escape_html(&text);

    // 5. Headings → <b>…</b>, per line.
    text = text
        .split('\n')
        .map(|line| match heading_re().captures(line) {
            Some(c) => format!("<b>{}</b>", &c[2]),
            None => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");

    text = collapse_blockquotes(&text);

    // Horizontal rules → dropped (see `strip_horizontal_rules`).
    text = strip_horizontal_rules(&text);

    // 6. Inline formatting.
    text = apply_inline_transforms(&text);

    // 7. Substitute the placeholders back in.
    let spans = protected.borrow();
    placeholder_re()
        .replace_all(&text, |c: &Captures| {
            c[1].parse::<usize>()
                .ok()
                .and_then(|i| spans.get(i).cloned())
                .unwrap_or_default()
        })
        .into_owned()
}

/// Wrap pipe-delimited markdown tables in `<pre>` so they render monospaced.
fn wrap_tables(text: &str, placeholder: &dyn Fn(String) -> String) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if table_row_re().is_match(line)
            && i + 1 < lines.len()
            && table_sep_re().is_match(lines[i + 1])
        {
            let mut rows: Vec<&str> = Vec::new();
            let mut j = i;
            while j < lines.len() && table_row_re().is_match(lines[j]) {
                rows.push(lines[j]);
                j += 1;
            }
            out.push(placeholder(format!(
                "<pre>{}</pre>",
                escape_html(&rows.join("\n"))
            )));
            i = j;
        } else {
            out.push(line.to_string());
            i += 1;
        }
    }
    out.join("\n")
}

/// Bold / italic / strikethrough, in the order the TS applies them.
///
/// The TS underscore/asterisk rules use a trailing lookahead
/// (`(?=[^_\w]|$)`), which the `regex` crate cannot express. They are matched
/// by [`replace_delimited`], which reproduces the JS leftmost-first result:
/// the same boundary classes on both sides, the same non-delimiter body, and
/// a zero-width trailing check so the boundary char stays available as the
/// next match's leading char (so `_a_ _b_` italicises both).
fn apply_inline_transforms(text: &str) -> String {
    let text = strike_re().replace_all(text, "<s>$1</s>");
    let text = bold_star_re().replace_all(&text, "<b>$1</b>");
    let text = replace_delimited(&text, '_', 2, |c| !is_word(c), |c| !is_word(c), "b");
    let text = replace_delimited(
        &text,
        '*',
        1,
        |c| !is_word(c) && c != '*',
        |c| !is_word(c) && c != '*',
        "i",
    );
    replace_delimited(&text, '_', 1, |c| !is_word(c), |c| !is_word(c), "i")
}

/// ECMAScript `\w`: ASCII word characters only.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `text.replace(/(^|[^\w]) DELIM{width} ([^\nDELIM]+?) DELIM{width} (?=trail|$)/g, ...)`
///
/// The leading char is consumed and re-emitted (as `$1` is in the TS); the
/// trailing condition is zero-width. The body cannot contain the delimiter or
/// a newline, so — exactly as in the JS engine — there is only one possible
/// closing delimiter per candidate opening, and a failed trailing check fails
/// that start position outright.
fn replace_delimited(
    text: &str,
    delim: char,
    width: usize,
    lead_ok: impl Fn(char) -> bool,
    trail_ok: impl Fn(char) -> bool,
    tag: &str,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::new();
    let mut i = 0usize;
    while i < n {
        let mut matched: Option<(usize, usize, bool, usize)> = None; // start, after, zero-width lead, body_start
        let mut p = i;
        while p < n {
            // Alternative 1: `^` — only at the very start of the string.
            if p == 0 {
                if let Some((body_start, after)) = delim_match(&chars, p, delim, width) {
                    if trail_ok_at(&chars, after, &trail_ok) {
                        matched = Some((p, after, true, body_start));
                        break;
                    }
                }
            }
            // Alternative 2: one leading char, then the delimiter.
            if lead_ok(chars[p]) {
                if let Some((body_start, after)) = delim_match(&chars, p + 1, delim, width) {
                    if trail_ok_at(&chars, after, &trail_ok) {
                        matched = Some((p, after, false, body_start));
                        break;
                    }
                }
            }
            p += 1;
        }
        let Some((start, after, zero_width, body_start)) = matched else {
            out.extend(&chars[i..]);
            break;
        };
        out.extend(&chars[i..start]);
        if !zero_width {
            out.push(chars[start]); // the consumed leading char (`$1`)
        }
        let body: String = chars[body_start..after - width].iter().collect();
        out.push_str(&format!("<{tag}>{body}</{tag}>"));
        i = after;
    }
    out
}

/// Opening delimiter at `at`, a non-empty body free of `delim` and `\n`, then
/// the closing delimiter. Returns `(body_start, after_closing)`.
fn delim_match(chars: &[char], at: usize, delim: char, width: usize) -> Option<(usize, usize)> {
    if at + width > chars.len() || !chars[at..at + width].iter().all(|c| *c == delim) {
        return None;
    }
    let body_start = at + width;
    let mut k = body_start;
    while k < chars.len() && chars[k] != delim && chars[k] != '\n' {
        k += 1;
    }
    if k == body_start {
        return None; // `+?` needs at least one char
    }
    if k + width > chars.len() || !chars[k..k + width].iter().all(|c| *c == delim) {
        return None;
    }
    Some((body_start, k + width))
}

fn trail_ok_at(chars: &[char], at: usize, trail_ok: &impl Fn(char) -> bool) -> bool {
    at == chars.len() || trail_ok(chars[at])
}

/// ECMAScript `\s` for one char (WhiteSpace + LineTerminator).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// ECMAScript LineTerminator — the chars the `m` flag treats as line breaks.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `text.replace(/^\s*[-*_]{3,}\s*$/gm, "")` with ECMAScript classes: `\s`
/// includes every line break, so the pattern spans lines (`"*** \r\n"`
/// collapses to nothing), and `$` matches before any LineTerminator, not just
/// `\n` — which `(?m)` in the `regex` crate cannot express.
fn strip_horizontal_rules(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::new();
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < n {
        if i == 0 || is_line_terminator(chars[i - 1]) {
            // Greedy `\s*` first, then `[-*_]{3,}`, then `\s*`, then `$`.
            let mut ws_end = i;
            while ws_end < n && is_js_whitespace(chars[ws_end]) {
                ws_end += 1;
            }
            let mut hit: Option<usize> = None;
            let mut q = ws_end;
            'outer: loop {
                let mut r = q;
                while r < n && matches!(chars[r], '-' | '*' | '_') {
                    r += 1;
                }
                if r - q >= 3 {
                    let mut s = r;
                    while s < n && is_js_whitespace(chars[s]) {
                        s += 1;
                    }
                    let mut t = s;
                    loop {
                        if t == n || is_line_terminator(chars[t]) {
                            hit = Some(t);
                            break 'outer;
                        }
                        if t == r {
                            break;
                        }
                        t -= 1;
                    }
                }
                if q == i {
                    break;
                }
                q -= 1;
            }
            if let Some(end) = hit {
                out.extend(&chars[copied..i]);
                copied = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.extend(&chars[copied..]);
    out
}

/// Collapse consecutive `> ` lines (already escaped to `&gt;`) into one
/// `<blockquote>` block.
fn collapse_blockquotes(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut buffer: Vec<String> = Vec::new();
    let flush = |out: &mut Vec<String>, buffer: &mut Vec<String>| {
        if buffer.is_empty() {
            return;
        }
        out.push(format!("<blockquote>{}</blockquote>", buffer.join("\n")));
        buffer.clear();
    };
    for line in text.split('\n') {
        match blockquote_re().captures(line) {
            Some(c) => buffer.push(c.get(1).map(|m| m.as_str()).unwrap_or("").to_string()),
            None => {
                flush(&mut out, &mut buffer);
                out.push(line.to_string());
            }
        }
    }
    flush(&mut out, &mut buffer);
    out.join("\n")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `escapeHtml` plus `"` for attribute values.
fn escape_html_attr(s: &str) -> String {
    escape_html(s).replace('"', "&quot;")
}

fn strip_trailing_newline(s: &str) -> &str {
    s.strip_suffix('\n').unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors tests/channels-telegramFormat.test.ts.

    #[test]
    fn empty_input() {
        assert_eq!(markdown_to_telegram_html(""), "");
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(
            markdown_to_telegram_html("hello world, no formatting here."),
            "hello world, no formatting here."
        );
    }

    #[test]
    fn escapes_angle_and_ampersand_in_literal_text() {
        assert_eq!(
            markdown_to_telegram_html("a < b && c > d"),
            "a &lt; b &amp;&amp; c &gt; d"
        );
    }

    #[test]
    fn sentinels_are_stripped_from_input() {
        assert_eq!(markdown_to_telegram_html("a\u{0}b\u{1}c"), "abc");
    }

    #[test]
    fn bold_star_and_underscore() {
        assert_eq!(
            markdown_to_telegram_html("hello **world**"),
            "hello <b>world</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("hello __world__"),
            "hello <b>world</b>"
        );
    }

    #[test]
    fn italic_star_and_underscore() {
        assert_eq!(
            markdown_to_telegram_html("hello *world*"),
            "hello <i>world</i>"
        );
        assert_eq!(
            markdown_to_telegram_html("hello _world_ ok"),
            "hello <i>world</i> ok"
        );
    }

    #[test]
    fn mid_word_underscore_does_not_italicize_identifiers() {
        assert_eq!(
            markdown_to_telegram_html("`battery_alarm` and `battery_fault`"),
            "<code>battery_alarm</code> and <code>battery_fault</code>"
        );
        assert_eq!(
            markdown_to_telegram_html("look at battery_alarm here"),
            "look at battery_alarm here"
        );
    }

    #[test]
    fn strikethrough() {
        assert_eq!(markdown_to_telegram_html("~~gone~~"), "<s>gone</s>");
    }

    #[test]
    fn multiple_inline_transforms_in_one_line() {
        assert_eq!(
            markdown_to_telegram_html("**bold** and *italic* and `code`"),
            "<b>bold</b> and <i>italic</i> and <code>code</code>"
        );
    }

    #[test]
    fn inline_code_escapes_html() {
        assert_eq!(
            markdown_to_telegram_html("`<script>alert(1)</script>`"),
            "<code>&lt;script&gt;alert(1)&lt;/script&gt;</code>"
        );
    }

    #[test]
    fn inline_code_is_not_processed_for_formatting() {
        assert_eq!(
            markdown_to_telegram_html("`**not bold**`"),
            "<code>**not bold**</code>"
        );
    }

    #[test]
    fn inline_code_does_not_cross_newline() {
        assert_eq!(markdown_to_telegram_html("`a\nb`"), "`a\nb`");
    }

    #[test]
    fn fenced_code_block_without_language() {
        assert_eq!(
            markdown_to_telegram_html("```\nfoo\nbar\n```"),
            "<pre>foo\nbar</pre>"
        );
    }

    #[test]
    fn fenced_code_block_with_language() {
        assert_eq!(
            markdown_to_telegram_html("```python\nprint(1)\n```"),
            "<pre><code class=\"language-python\">print(1)</code></pre>"
        );
    }

    #[test]
    fn fenced_block_escapes_html_inside() {
        assert_eq!(
            markdown_to_telegram_html("```\n<div>a & b</div>\n```"),
            "<pre>&lt;div&gt;a &amp; b&lt;/div&gt;</pre>"
        );
    }

    #[test]
    fn fenced_block_keeps_inner_backticks() {
        assert_eq!(
            markdown_to_telegram_html("```\nuse `xyz` directly\n```"),
            "<pre>use `xyz` directly</pre>"
        );
    }

    #[test]
    fn link_with_text() {
        assert_eq!(
            markdown_to_telegram_html("[Power Forum](https://example.com/x)"),
            "<a href=\"https://example.com/x\">Power Forum</a>"
        );
    }

    #[test]
    fn link_href_is_attribute_escaped() {
        assert_eq!(
            markdown_to_telegram_html("[x](https://e.com/?q=a&b=\"c\")"),
            "<a href=\"https://e.com/?q=a&amp;b=&quot;c&quot;\">x</a>"
        );
    }

    #[test]
    fn link_with_bold_label() {
        assert_eq!(
            markdown_to_telegram_html("[**bold**](https://e.com)"),
            "<a href=\"https://e.com\"><b>bold</b></a>"
        );
    }

    #[test]
    fn link_with_title_is_accepted() {
        assert_eq!(
            markdown_to_telegram_html("[t](https://e.com \"title\")"),
            "<a href=\"https://e.com\">t</a>"
        );
    }

    #[test]
    fn link_inside_surrounding_prose() {
        assert_eq!(
            markdown_to_telegram_html("see [docs](https://e.com) for details"),
            "see <a href=\"https://e.com\">docs</a> for details"
        );
    }

    #[test]
    fn headings_become_bold() {
        assert_eq!(markdown_to_telegram_html("# Hello"), "<b>Hello</b>");
        assert_eq!(markdown_to_telegram_html("###### Tiny"), "<b>Tiny</b>");
        assert_eq!(
            markdown_to_telegram_html("issue #123 was opened"),
            "issue #123 was opened"
        );
        assert_eq!(markdown_to_telegram_html("#nospace"), "#nospace");
    }

    #[test]
    fn blockquotes_collapse() {
        assert_eq!(
            markdown_to_telegram_html("> first\n> second\nplain"),
            "<blockquote>first\nsecond</blockquote>\nplain"
        );
    }

    #[test]
    fn horizontal_rule_is_dropped() {
        assert_eq!(markdown_to_telegram_html("a\n---\nb"), "a\n\nb");
        assert_eq!(markdown_to_telegram_html("*** \n"), "");
        // JS `\s` spans lines, so the trailing newline is eaten with the rule.
        assert_eq!(markdown_to_telegram_html("*** \r\n"), "");
        assert_eq!(markdown_to_telegram_html("\n***"), "");
    }

    #[test]
    fn list_markers_stay_plain_text() {
        assert_eq!(
            markdown_to_telegram_html("- one\n- two\n- three"),
            "- one\n- two\n- three"
        );
    }

    #[test]
    fn bold_inside_a_list_item_works() {
        assert_eq!(
            markdown_to_telegram_html("- **Voltage:** 52.85 V\n- **SOC:** 61%"),
            "- <b>Voltage:</b> 52.85 V\n- <b>SOC:</b> 61%"
        );
    }

    #[test]
    fn simple_pipe_table_becomes_pre() {
        let md = [
            "| Name | Value |",
            "|------|-------|",
            "| SOC  | 61%   |",
            "| Temp | 27°C  |",
        ]
        .join("\n");
        assert_eq!(
            markdown_to_telegram_html(&md),
            "<pre>| Name | Value |\n|------|-------|\n| SOC  | 61%   |\n| Temp | 27°C  |</pre>"
        );
    }

    #[test]
    fn table_rows_with_surrounding_whitespace() {
        let md = ["  | A | B |  ", "  |---|---|  ", "  | 1 | 2 |  "].join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("<pre>"));
        assert!(html.contains("| A | B |"));
    }

    #[test]
    fn table_with_alignment_colons() {
        let md = [
            "| Left | Center | Right |",
            "|:-----|:------:|------:|",
            "| a    | b      | c     |",
        ]
        .join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("<pre>"));
        assert!(html.contains("|:-----|:------:|------:|"));
    }

    #[test]
    fn two_tables_separated_by_text() {
        let md = [
            "| A | B |",
            "|---|---|",
            "| 1 | 2 |",
            "",
            "Some text in between.",
            "",
            "| X | Y |",
            "|---|---|",
            "| 3 | 4 |",
        ]
        .join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("Some text in between."));
        assert_eq!(html.matches("<pre>").count(), 2);
    }

    #[test]
    fn bold_markers_inside_table_cells_stay_literal() {
        let md = ["| Key | Value |", "|-----|-------|", "| **SOC** | 61% |"].join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("| **SOC** | 61% |"));
        assert!(!html.contains("<b>SOC</b>"));
    }

    #[test]
    fn table_cells_escape_html_inside_pre() {
        let md = [
            "| Op | Result |",
            "|----|--------|",
            "| a < b | true |",
            "| a & b | false |",
        ]
        .join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("a &lt; b"));
        assert!(html.contains("a &amp; b"));
    }

    #[test]
    fn single_pipe_in_prose_is_not_a_table() {
        let html = markdown_to_telegram_html("Voltage: 52 V | Current: 10 A");
        assert!(!html.contains("<pre>"));
    }

    #[test]
    fn isolated_pipe_without_separator_is_not_a_table() {
        let html = markdown_to_telegram_html("| just a pipe character in prose |");
        assert!(!html.contains("<pre>"));
    }

    #[test]
    fn realistic_deye_fault_reply_renders_cleanly() {
        let md = [
            "**F56 = `DC_VoltLow_Fault`** — inverter thinks battery DC voltage dropped too low.",
            "",
            "**But your battery looks fine:**",
            "- Voltage: **52.85 V** (healthy for 48 V LiFePO4)",
            "- `battery_alarm` and `battery_fault` sensors both **OK**",
        ]
        .join("\n");
        let html = markdown_to_telegram_html(&md);
        assert!(html.contains("<b>F56 = <code>DC_VoltLow_Fault</code></b>"));
        assert!(html.contains("<code>battery_alarm</code>"));
        assert!(html.contains("<code>battery_fault</code>"));
        assert!(html.contains("<b>52.85 V</b>"));
        assert!(html.contains("- "));
        assert!(!html.contains("**"));
    }

    // Edge cases from the JS-regex parity work (each pinned against node
    // running the TS module, and covered by the randomized differential).

    #[test]
    fn bold_underscore_needs_a_boundary_after_the_closing_pair() {
        assert_eq!(markdown_to_telegram_html("__a__b__"), "__a__b__");
        assert_eq!(markdown_to_telegram_html("__a__x"), "__a__x");
        assert_eq!(markdown_to_telegram_html("a__b__ c"), "a__b__ c");
        assert_eq!(markdown_to_telegram_html("x __b__ y"), "x <b>b</b> y");
    }

    #[test]
    fn a_boundary_char_can_lead_the_next_match() {
        assert_eq!(markdown_to_telegram_html("_a_ _b_"), "<i>a</i> <i>b</i>");
    }

    #[test]
    fn triple_asterisk_is_bold_inside_italic() {
        assert_eq!(markdown_to_telegram_html("***x***"), "<i><b>x</b></i>");
    }

    #[test]
    fn arithmetic_asterisks_are_left_alone() {
        assert_eq!(markdown_to_telegram_html("5 * 2 = 10"), "5 * 2 = 10");
    }

    #[test]
    fn js_whitespace_rules_apply_at_boundaries() {
        // U+FEFF is ECMAScript whitespace (so it separates `_x_`), U+0085 is not.
        assert_eq!(markdown_to_telegram_html("\u{FEFF}_x_"), "\u{FEFF}<i>x</i>");
        assert_eq!(markdown_to_telegram_html("\u{85}_x_"), "\u{85}<i>x</i>");
    }

    #[test]
    fn placeholder_substitution_handles_many_islands() {
        assert_eq!(
            markdown_to_telegram_html("`a` and `b` and ```\nc\n```"),
            "<code>a</code> and <code>b</code> and <pre>c</pre>"
        );
    }
}

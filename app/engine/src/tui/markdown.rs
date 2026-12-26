//! Markdown, as ROWS (`src/tui/markdown.ts`, phantombot#481).
//!
//! The harness writes markdown — that is what every other surface renders and
//! what the model is trained to produce. The TUI transcript renders it through
//! this module: headings, fenced code, pipe tables, lists, quotes, rules and
//! inline bold/italic/code/links. It is deliberately not a CommonMark
//! implementation — it is a terminal transcript.
//!
//! ## Rows, not strings
//!
//! `transcript.ts` is a flat list of ROWS and the screen draws exactly those
//! rows. A rendered line is a [`RichLine`] of [`Span`]s — text plus attributes
//! and a semantic tone — so nothing here emits colour codes: escapes are not
//! glyphs and would be measured wrong.
//!
//! ## Width is a hard input
//!
//! Every block takes the available width and either word-wraps (prose, list
//! items, quotes) or truncates with an ellipsis (code rows, table cells).
//! Width is measured in terminal COLUMNS as `string-width` measures it: wide
//! (CJK, emoji) glyphs count two, combining marks count none. The whole
//! module is a pure function of (text, width), so a resize simply re-renders
//! at the new width — there is no cached layout to invalidate.
//!
//! Two deliberate divergences from the TS: an ANSI escape sequence in the
//! input is not stripped or zero-counted (spans never carry one), and an
//! emoji ZWJ sequence counts as its parts (2 + 0 + 2) rather than the 2
//! `string-width` charges for the sequence. Grapheme clustering implements
//! only the Extend / SpacingMark / ZWJ / Prepend attachment rules of UAX #29,
//! not the full table (no Indic conjunct or Hangul syllable collapsing).

use icu_properties::props::{
    DefaultIgnorableCodePoint, EastAsianWidth, GeneralCategory, GraphemeClusterBreak,
};
use icu_properties::{CodePointMapData, CodePointMapDataBorrowed, CodePointSetDataBorrowed};
use regex::Regex;
use std::sync::OnceLock;

/// One run of text with uniform attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    /// Inline code or a fenced-code row: rendered in the code tone.
    pub code: bool,
    pub underline: bool,
    /// Semantic colour, resolved to a theme colour by the screen.
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Dim,
    Accent,
    Ok,
}

impl Span {
    fn new(text: &str) -> Self {
        Span {
            text: text.to_string(),
            bold: false,
            italic: false,
            code: false,
            underline: false,
            tone: None,
        }
    }

    /// `{ ...base, text }` — the same attributes, new text.
    fn restyled(base: &Span, text: &str) -> Self {
        Span {
            text: text.to_string(),
            ..base.clone()
        }
    }
}

/// One drawable row: spans plus the left indent, in columns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RichLine {
    pub spans: Vec<Span>,
    pub indent: usize,
}

const BULLET: &str = "•";
const ELLIPSIS: &str = "…";
/// Columns a list item's body keeps before its indent stops growing.
const MIN_LIST_BODY: usize = 4;
const CELL_FLOOR: usize = 3;
/// " │ "
const GAP: usize = 3;

// ---------------------------------------------------------------- widths

fn eaw() -> CodePointMapDataBorrowed<'static, EastAsianWidth> {
    CodePointMapData::<EastAsianWidth>::new()
}

fn gc() -> CodePointMapDataBorrowed<'static, GeneralCategory> {
    CodePointMapData::<GeneralCategory>::new()
}

fn gcb() -> CodePointMapDataBorrowed<'static, GraphemeClusterBreak> {
    CodePointMapData::<GraphemeClusterBreak>::new()
}

fn default_ignorable() -> CodePointSetDataBorrowed<'static> {
    CodePointSetDataBorrowed::new::<DefaultIgnorableCodePoint>()
}

/// JS whitespace (`\s` and `trim()`): Unicode `White_Space` minus U+0085 NEL
/// (not `\s` in an ECMAScript regex), plus U+FEFF (a BOM counts as `\s`).
pub(crate) fn js_space(c: char) -> bool {
    c == '\u{FEFF}' || (c != '\u{0085}' && c.is_whitespace())
}

/// JavaScript `trimStart()`: the `js_space` set, not Rust's Unicode trim
/// (U+0085 is not JS whitespace, U+FEFF is).
fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(js_space)
}

/// JavaScript `trimEnd()`.
fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(js_space)
}

/// JavaScript `trim()`.
fn js_trim(s: &str) -> &str {
    js_trim_end(js_trim_start(s))
}

/// ECMAScript `\s` as a regex character class body: Unicode White_Space plus
/// the BOM, minus U+0085 (Rust's `\s` is the Unicode class, which differs).
pub(crate) const JS_SPACE_CLASS: &str = r"[\t\n\x0b\x0c\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

/// Columns one scalar occupies in a terminal, the way `string-width` counts
/// it: East-Asian wide/fullwidth glyphs are two, marks, format and control
/// characters and default-ignorable code points are none, everything else one.
fn char_width(c: char) -> usize {
    let gc = gc().get(c);
    if matches!(
        gc,
        GeneralCategory::NonspacingMark
            | GeneralCategory::EnclosingMark
            | GeneralCategory::Format
            | GeneralCategory::Control
            | GeneralCategory::Surrogate
    ) || default_ignorable().contains(c)
    {
        return 0;
    }
    match eaw().get(c) {
        EastAsianWidth::Wide | EastAsianWidth::Fullwidth => 2,
        _ => 1,
    }
}

/// Visible width in TERMINAL COLUMNS — not code points.
pub fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// The grapheme clusters of a string: the smallest unit safe to cut between.
/// A base plus its combining marks and a ZWJ-joined sequence stay one cluster.
pub fn graphemes(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut extend_next = true;
    let mut prev_zwj = false;
    for (i, c) in text.char_indices() {
        if extend_next {
            extend_next = false;
            start = i;
            prev_zwj = c == '\u{200D}';
            continue;
        }
        let g = gcb().get(c);
        let attach = prev_zwj
            || g == GraphemeClusterBreak::Extend
            || g == GraphemeClusterBreak::SpacingMark
            || g == GraphemeClusterBreak::ZWJ;
        prev_zwj = g == GraphemeClusterBreak::ZWJ;
        if !attach {
            out.push(&text[start..i]);
            start = i;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The longest prefix of `text` that fits `width` columns, cut only between
/// grapheme clusters.
pub fn slice_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text_width(text) <= width {
        return text.to_string();
    }
    let mut used = 0usize;
    let mut out = String::new();
    for g in graphemes(text) {
        let w = text_width(g);
        if used + w > width {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out
}

fn width_of(spans: &[Span]) -> usize {
    spans.iter().map(|s| text_width(&s.text)).sum()
}

/// Truncate a run of spans to `width`, marking the cut with an ellipsis.
pub fn truncate_spans(spans: &[Span], width: usize) -> Vec<Span> {
    if width == 0 {
        return Vec::new();
    }
    if width_of(spans) <= width {
        return spans.to_vec();
    }
    let mut out: Vec<Span> = Vec::new();
    // The ellipsis itself costs a column, so the content budget is one short.
    let mut left = width - 1;
    for span in spans {
        if left == 0 {
            break;
        }
        let text = slice_to_width(&span.text, left);
        if text.is_empty() {
            continue;
        }
        left -= text_width(&text);
        out.push(Span::restyled(span, &text));
    }
    out.push(Span {
        text: ELLIPSIS.to_string(),
        tone: Some(Tone::Dim),
        ..Span::new("")
    });
    out
}

fn same_style(a: &Span, b: &Span) -> bool {
    a.bold == b.bold
        && a.italic == b.italic
        && a.code == b.code
        && a.underline == b.underline
        && a.tone == b.tone
}

fn push_piece(row: &mut Vec<Span>, used: &mut usize, span: &Span, text: &str) {
    if let Some(last) = row.last_mut() {
        if same_style(last, span) {
            last.text.push_str(text);
            *used += text_width(text);
            return;
        }
    }
    row.push(Span::restyled(span, text));
    *used += text_width(text);
}

/// Split into alternating word and whitespace runs (`split(/(\s+)/)`).
fn split_ws_runs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_ws: Option<bool> = None;
    for c in text.chars() {
        let ws = js_space(c);
        if let Some(prev) = cur_ws {
            if prev != ws {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur_ws = Some(ws);
        cur.push(c);
    }
    out.push(cur);
    out
}

/// Word-wrap a run of spans to `width`, preserving attributes across the
/// break. A word longer than the line is hard-split rather than allowed to
/// overflow.
pub fn wrap_spans(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let limit = width.max(1);
    let mut rows: Vec<Vec<Span>> = Vec::new();
    let mut row: Vec<Span> = Vec::new();
    let mut used = 0usize;

    for span in spans {
        // Keep the separators: a run is split into words AND the gaps between
        // them, so a wrap point is always at a real space.
        for piece in split_ws_runs(&span.text) {
            if piece.is_empty() {
                continue;
            }
            if piece.chars().all(js_space) {
                // Trailing whitespace never starts a row.
                if used > 0 && used < limit {
                    let t = slice_to_width(&piece, limit - used);
                    push_piece(&mut row, &mut used, span, &t);
                }
                continue;
            }
            let mut word: &str = &piece;
            while !word.is_empty() {
                let room = limit.saturating_sub(used);
                if text_width(word) <= room {
                    push_piece(&mut row, &mut used, span, word);
                    break;
                }
                if used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    continue;
                }
                // Longer than a whole row: hard-split it, between graphemes.
                // A single cluster wider than the row is emitted anyway —
                // nothing narrower exists and taking it makes the loop end.
                let mut head = slice_to_width(word, limit);
                if head.is_empty() {
                    head = graphemes(word)
                        .first()
                        .map(|g| g.to_string())
                        .unwrap_or_else(|| word.to_string());
                }
                push_piece(&mut row, &mut used, span, &head);
                word = &word[head.len()..];
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
        }
    }
    rows.push(row);

    // Drop trailing spaces left at a break.
    for r in rows.iter_mut() {
        if let Some(last) = r.last_mut() {
            let trimmed = js_trim_end(&last.text).to_string();
            last.text = trimmed;
        }
    }
    let total = rows.len();
    rows.into_iter()
        .enumerate()
        .filter(|(i, r)| *i == 0 || !r.is_empty() || total == 1)
        .map(|(_, r)| r)
        .collect()
}

// --------------------------------------------------------- inline markup

/// `{ ...base, ...extra }`: the extra's text with its attributes laid over the
/// base's.
fn overlay(base: &Span, extra: &Span) -> Span {
    Span {
        text: extra.text.clone(),
        bold: base.bold || extra.bold,
        italic: base.italic || extra.italic,
        code: base.code || extra.code,
        underline: base.underline || extra.underline,
        tone: extra.tone.or(base.tone),
    }
}

/// Inline markup inside one logical line. Precedence is code → link → bold →
/// italic, which is what stops the `*` in a `` `a * b` `` snippet from opening
/// emphasis. Anything unmatched is left as literal text.
pub fn inline_spans(text: &str) -> Vec<Span> {
    inline_spans_styled(text, &Span::new(""))
}

/// [`inline_spans`] under a base style (table header cells are bold).
pub fn inline_spans_styled(text: &str, base: &Span) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match next_marker(rest) {
            None => {
                let t = unescape(rest);
                if !t.is_empty() {
                    out.push(Span::restyled(base, &t));
                }
                break;
            }
            Some(m) => {
                let head = unescape(&rest[..m.index]);
                if !head.is_empty() {
                    out.push(Span::restyled(base, &head));
                }
                rest = &rest[m.end..];
                for s in &m.spans {
                    out.push(overlay(base, s));
                }
            }
        }
    }
    out.into_iter().filter(|s| !s.text.is_empty()).collect()
}

fn unescape(text: &str) -> String {
    const ESCAPABLE: &str = "\\`*_[]()#>|~-";
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if ESCAPABLE.contains(next) {
                    out.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

struct Marker {
    index: usize,
    end: usize,
    spans: Vec<Span>,
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The byte index of the char before `i`, if any.
fn prev_char(text: &str, i: usize) -> Option<char> {
    text[..i].chars().next_back()
}

fn escaped(text: &str, i: usize) -> bool {
    prev_char(text, i) == Some('\\')
}

/// `(?<!\\)`([^`]+)`` — the leftmost backticked code run.
fn find_code(text: &str) -> Option<Marker> {
    let ticks: Vec<usize> = text.match_indices('`').map(|(i, _)| i).collect();
    for pair in ticks.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if escaped(text, a) {
            continue;
        }
        if b > a + 1 {
            return Some(Marker {
                index: a,
                end: b + 1,
                spans: vec![Span {
                    text: text[a + 1..b].to_string(),
                    code: true,
                    tone: Some(Tone::Ok),
                    ..Span::new("")
                }],
            });
        }
    }
    None
}

/// `(?<!\\)\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)`
fn find_link(text: &str) -> Option<Marker> {
    let bytes = text.as_bytes();
    for (i, _) in text.match_indices('[') {
        if escaped(text, i) {
            continue;
        }
        // label: up to the first ']'
        let Some(close) = text[i + 1..].find(']').map(|o| i + 1 + o) else {
            continue;
        };
        let label = &text[i + 1..close];
        if bytes.get(close + 1) != Some(&b'(') {
            continue;
        }
        let url_start = close + 2;
        let mut j = url_start;
        while j < bytes.len() {
            let c = text[j..].chars().next().unwrap();
            if c == ')' || js_space(c) {
                break;
            }
            j += c.len_utf8();
        }
        if j == url_start {
            continue;
        }
        let url = &text[url_start..j];
        // optional ` "title"` then ')'
        let mut k = j;
        if k < bytes.len() && js_space(text[k..].chars().next().unwrap()) {
            let mut m = k;
            while m < bytes.len() {
                let c = text[m..].chars().next().unwrap();
                if !js_space(c) {
                    break;
                }
                m += c.len_utf8();
            }
            if m < bytes.len() && text[m..].starts_with('"') {
                if let Some(q) = text[m + 1..].find('"') {
                    let after = m + 1 + q + 1;
                    if after < bytes.len() && text[after..].starts_with(')') {
                        k = after;
                    }
                }
            }
        }
        if k < bytes.len() && text[k..].starts_with(')') {
            let trimmed = js_trim(label);
            let spans = if trimmed.is_empty() || trimmed == url {
                vec![Span {
                    text: url.to_string(),
                    underline: true,
                    tone: Some(Tone::Accent),
                    ..Span::new("")
                }]
            } else {
                vec![
                    Span {
                        text: trimmed.to_string(),
                        underline: true,
                        tone: Some(Tone::Accent),
                        ..Span::new("")
                    },
                    Span {
                        text: format!(" ({url})"),
                        tone: Some(Tone::Dim),
                        ..Span::new("")
                    },
                ]
            };
            return Some(Marker {
                index: i,
                end: k + 1,
                spans,
            });
        }
    }
    None
}

/// `(?<!\\)(\*\*|__)(?=\S)([\s\S]*?\S)\1`
fn find_bold(text: &str) -> Option<Marker> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let mark = text[i..].chars().next().unwrap();
        let doubled = (mark == '*' || mark == '_')
            && text[i + mark.len_utf8()..].starts_with(mark)
            && !escaped(text, i);
        if !doubled {
            i += mark.len_utf8();
            continue;
        }
        let marker = if mark == '*' { "**" } else { "__" };
        let first = text[i + 2..].chars().next();
        let next_is_content = matches!(first, Some(c) if !js_space(c));
        if next_is_content {
            // Lazy scan for the closing marker with a non-space before it.
            let mut j = i + 2;
            while j + 1 < bytes.len() {
                if text[j..].starts_with(marker) {
                    let content = &text[i + 2..j];
                    let ok = !content.is_empty()
                        && content.chars().next_back().is_some_and(|c| !js_space(c));
                    if ok {
                        let base = Span {
                            bold: true,
                            ..Span::new("")
                        };
                        let spans = inline_spans_styled(content, &base);
                        return Some(Marker {
                            index: i,
                            end: j + 2,
                            spans,
                        });
                    }
                }
                let c = text[j..].chars().next().unwrap();
                j += c.len_utf8();
            }
        }
        let c = text[i..].chars().next().unwrap();
        i += c.len_utf8();
    }
    None
}

/// `(?<!\\|\w)(\*|_)(?=\S)([^*_]*?\S)\1(?!\w)`
fn find_italic(text: &str) -> Option<Marker> {
    let mut i = 0usize;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap();
        if c != '*' && c != '_' {
            i += c.len_utf8();
            continue;
        }
        let blocked = escaped(text, i) || prev_char(text, i).is_some_and(is_word_char);
        let next = text[i + c.len_utf8()..].chars().next();
        let opens = matches!(next, Some(n) if !js_space(n));
        if blocked || !opens {
            i += c.len_utf8();
            continue;
        }
        // The lazy body `[^*_]*?\S` runs up to its final non-space char, which may
        // itself be a marker; the closer sits one char after it.
        let body_start = i + 1;
        let mut j = body_start;
        while j < text.len() {
            let d = text[j..].chars().next().unwrap();
            let after = j + d.len_utf8();
            if !js_space(d)
                && text[after..].starts_with(c)
                && text[after + 1..]
                    .chars()
                    .next()
                    .is_none_or(|a| !is_word_char(a))
            {
                let base = Span {
                    italic: true,
                    ..Span::new("")
                };
                let spans = inline_spans_styled(&text[body_start..after], &base);
                return Some(Marker {
                    index: i,
                    end: after + 1,
                    spans,
                });
            }
            if d == '*' || d == '_' {
                break;
            }
            j = after;
        }
        i += c.len_utf8();
    }
    None
}

fn next_marker(text: &str) -> Option<Marker> {
    let mut best: Option<Marker> = None;
    for found in [
        find_code(text),
        find_link(text),
        find_bold(text),
        find_italic(text),
    ]
    .into_iter()
    .flatten()
    {
        // Ties keep the earlier pattern: code → link → bold → italic.
        let earlier = best.as_ref().is_none_or(|b| found.index < b.index);
        if earlier {
            best = Some(found);
        }
    }
    best
}

// ------------------------------------------------------------ block parse

// The block regexes are built from JS_SPACE_CLASS so their `\s` is the
// ECMAScript set (U+0085 is not whitespace in JS; U+FEFF is), and their `\w`
// and `\d` are ASCII as JS's always are.

fn re_fence() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r"^{s}{{0,3}}(```+|~~~+){s}*([A-Za-z0-9_+\-]*){s}*$",
            s = JS_SPACE_CLASS
        ))
        .unwrap()
    })
}

fn re_heading() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r"^{s}{{0,3}}(#{{1,6}}){s}+(.*?){s}*#*{s}*$",
            s = JS_SPACE_CLASS
        ))
        .unwrap()
    })
}

fn re_quote() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^{s}{{0,3}}>{s}?(.*)$", s = JS_SPACE_CLASS)).unwrap())
}

fn re_list() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r"^({s}*)([-*+]|[0-9]{{1,3}}[.)]){s}+(.*)$",
            s = JS_SPACE_CLASS
        ))
        .unwrap()
    })
}

fn re_table_divider() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r"^{s}*\|?{s}*:?-{{1,}}:?{s}*(\|{s}*:?-{{1,}}:?{s}*)*\|?{s}*$",
            s = JS_SPACE_CLASS
        ))
        .unwrap()
    })
}

/// `^\s{0,3}([-*_])(?:\s*\1){2,}\s*$` — three or more of the same rule char.
fn is_rule(line: &str) -> bool {
    let trimmed = js_trim_start(line);
    if line[..line.len() - trimmed.len()].chars().count() > 3 {
        return false;
    }
    let Some(marker) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(marker, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0usize;
    for c in trimmed.chars() {
        if c == marker {
            count += 1;
        } else if !js_space(c) {
            return false;
        }
    }
    count >= 3
}

/// `^\s{0,3}` + three or more of `ch` + trailing whitespace to the end.
fn is_fence_closer(line: &str, ch: char) -> bool {
    let mut rest = line;
    let mut lead = 0usize;
    while let Some(c) = rest.chars().next() {
        if js_space(c) && lead < 3 {
            rest = &rest[c.len_utf8()..];
            lead += 1;
        } else {
            break;
        }
    }
    let mut count = 0usize;
    let mut trailing = false;
    for c in rest.chars() {
        if c == ch {
            if trailing {
                return false;
            }
            count += 1;
        } else if js_space(c) {
            trailing = true;
        } else {
            return false;
        }
    }
    count >= 3
}

/// Render markdown to drawable rows at a fixed width.
///
/// Pure: the same (text, width) always gives the same rows.
pub fn markdown_lines(text: &str, width: usize) -> Vec<RichLine> {
    let cols = width.max(8);
    let normalised = text.replace("\r\n", "\n").replace('\r', "\n");
    let src: Vec<&str> = normalised.split('\n').collect();
    let mut out: Vec<RichLine> = Vec::new();
    let mut i = 0usize;

    while i < src.len() {
        let line = src[i];

        if let Some(caps) = re_fence().captures(line) {
            let fence = caps.get(1).unwrap().as_str();
            let closer = fence.chars().next().unwrap();
            i += 1;
            let mut rows: Vec<&str> = Vec::new();
            while i < src.len() && !is_fence_closer(src[i], closer) {
                rows.push(src[i]);
                i += 1;
            }
            i += 1; // consume the closing fence (or fall off the end)
                    // Code is TRUNCATED, never wrapped: a re-flowed command line is a
                    // lie — it looks copy-pasteable and is not.
            for row in rows {
                let body = row.replace('\t', "  ");
                let span = Span {
                    text: body,
                    code: true,
                    tone: Some(Tone::Ok),
                    ..Span::new("")
                };
                out.push(RichLine {
                    indent: 1,
                    spans: truncate_spans(std::slice::from_ref(&span), cols.saturating_sub(1)),
                });
            }
            continue;
        }

        if let Some(caps) = re_heading().captures(line) {
            let content = caps.get(2).unwrap().as_str();
            let base = Span {
                bold: true,
                tone: Some(Tone::Accent),
                ..Span::new("")
            };
            for row in wrap_spans(&inline_spans_styled(content, &base), cols) {
                out.push(RichLine {
                    indent: 0,
                    spans: row,
                });
            }
            i += 1;
            continue;
        }

        if is_rule(line) {
            out.push(RichLine {
                indent: 0,
                spans: vec![Span {
                    text: "─".repeat(cols),
                    tone: Some(Tone::Dim),
                    ..Span::new("")
                }],
            });
            i += 1;
            continue;
        }

        let next_is_divider = src
            .get(i + 1)
            .is_some_and(|l| re_table_divider().is_match(l));
        if line.contains('|') && next_is_divider && !re_table_divider().is_match(line) {
            let header = split_row(line);
            let mut rows: Vec<Vec<String>> = Vec::new();
            i += 2;
            while i < src.len() && src[i].contains('|') && !js_trim(src[i]).is_empty() {
                rows.push(split_row(src[i]));
                i += 1;
            }
            out.extend(table_lines(&header, &rows, cols));
            continue;
        }

        if let Some(caps) = re_quote().captures(line) {
            let body_text = caps.get(1).unwrap().as_str();
            let base = Span {
                italic: true,
                tone: Some(Tone::Dim),
                ..Span::new("")
            };
            let body = inline_spans_styled(body_text, &base);
            for row in wrap_spans(&body, cols.saturating_sub(2).max(4)) {
                let mut spans = vec![Span {
                    text: "│ ".to_string(),
                    tone: Some(Tone::Dim),
                    ..Span::new("")
                }];
                spans.extend(row);
                out.push(RichLine { indent: 0, spans });
            }
            i += 1;
            continue;
        }

        if let Some(caps) = re_list().captures(line) {
            let lead_ws = caps.get(1).unwrap().as_str().replace('\t', "  ");
            let depth = lead_ws.chars().count() / 2;
            let marker_raw = caps.get(2).unwrap().as_str();
            let marker = if marker_raw.starts_with(|c: char| c.is_ascii_digit()) {
                marker_raw.to_string()
            } else {
                BULLET.to_string()
            };
            let lead = format!("{marker} ");
            // The indent is part of the row, so it is clamped to leave the
            // lead and a minimal body inside `cols` (phantombot#556).
            let max_indent = cols.saturating_sub(lead.chars().count() + MIN_LIST_BODY);
            let indent = (depth * 2).min(max_indent);
            let body = inline_spans(caps.get(3).unwrap().as_str());
            let body_cols = cols.saturating_sub(indent + lead.chars().count()).max(1);
            for (n, row) in wrap_spans(&body, body_cols).into_iter().enumerate() {
                let mut spans = vec![Span {
                    text: if n == 0 {
                        lead.clone()
                    } else {
                        " ".repeat(lead.chars().count())
                    },
                    tone: if n == 0 { Some(Tone::Accent) } else { None },
                    ..Span::new("")
                }];
                spans.extend(row);
                out.push(RichLine { indent, spans });
            }
            i += 1;
            continue;
        }

        if js_trim(line).is_empty() {
            out.push(RichLine::default());
            i += 1;
            continue;
        }

        for row in wrap_spans(&inline_spans(js_trim(line)), cols) {
            out.push(RichLine {
                indent: 0,
                spans: row,
            });
        }
        i += 1;
    }

    out
}

/// `| a | b |` → `["a", "b"]`, tolerating the pipes being absent at the ends.
fn split_row(line: &str) -> Vec<String> {
    let mut trimmed = js_trim(line);
    if let Some(rest) = trimmed.strip_prefix('|') {
        trimmed = rest;
    }
    if let Some(rest) = trimmed.strip_suffix('|') {
        trimmed = rest;
    }
    let mut cells: Vec<String> = Vec::new();
    let mut cell = String::new();
    // TS splits on `/(?<!\\)\|/`: a `|` is a separator unless the SINGLE
    // immediately preceding character is a backslash (so `a\\|b` with two
    // backslashes is one cell there, and here too).
    let mut prev_backslash = false;
    for c in trimmed.chars() {
        if c == '|' && !prev_backslash {
            cells.push(cell.clone());
            cell.clear();
        } else {
            cell.push(c);
        }
        prev_backslash = c == '\\';
    }
    cells.push(cell);
    cells
        .into_iter()
        .map(|c| js_trim(&c).replace("\\|", "|"))
        .collect()
}

/// How many columns can be shown at all in `cols` terminal columns.
pub fn fittable_columns(count: usize, cols: usize) -> usize {
    let room = ((cols + GAP) / (CELL_FLOOR + GAP)).max(1);
    count.min(room).max(1)
}

/// Shrink the widest columns until the row fits the budget.
pub fn fit_columns(natural: &[usize], budget: usize) -> Vec<usize> {
    let mut widths: Vec<usize> = natural.to_vec();
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let mut widest = 0usize;
        for c in 1..widths.len() {
            if widths[c] > widths[widest] {
                widest = c;
            }
        }
        if widths[widest] <= CELL_FLOOR {
            break;
        }
        widths[widest] -= 1;
        total -= 1;
    }
    widths
}

fn plain_width(cell: &str) -> usize {
    width_of(&inline_spans(cell))
}

fn pad_to(row: &[String], count: usize) -> Vec<String> {
    (0..count)
        .map(|c| row.get(c).cloned().unwrap_or_default())
        .collect()
}

/// A pipe table, fitted to the terminal: natural widths when it fits, widest
/// columns shrunk first (never below three columns), cells truncated with an
/// ellipsis, and trailing columns dropped with a dim `…` marker when even that
/// cannot fit.
fn table_lines(header: &[String], rows: &[Vec<String>], cols: usize) -> Vec<RichLine> {
    let all = header
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
        .max(1);
    let count = fittable_columns(all, cols);
    let dropped = all - count;
    let mut cells: Vec<Vec<String>> = vec![pad_to(header, count)];
    for r in rows {
        cells.push(pad_to(r, count));
    }
    let natural: Vec<usize> = (0..count)
        .map(|c| {
            cells
                .iter()
                .map(|r| plain_width(&r[c]))
                .max()
                .unwrap_or(0)
                .max(CELL_FLOOR)
        })
        .collect();
    // Reserve " …" for the drop marker, but only when it genuinely fits.
    let slack = cols.saturating_sub(count * CELL_FLOOR + GAP * (count - 1));
    let marker = if dropped > 0 && slack >= 2 { 2 } else { 0 };
    let budget = cols.saturating_sub(marker + GAP * (count - 1));
    let widths = fit_columns(&natural, budget);

    let sep = || Span {
        text: " │ ".to_string(),
        tone: Some(Tone::Dim),
        ..Span::new("")
    };
    let line = |row: &[String], bold: bool| -> RichLine {
        let mut spans: Vec<Span> = Vec::new();
        for (c, cell) in row.iter().take(count).enumerate() {
            if c > 0 {
                spans.push(sep());
            }
            let w = widths[c];
            let base = Span {
                bold,
                ..Span::new("")
            };
            let content = truncate_spans(&inline_spans_styled(cell, &base), w);
            let pad = w.saturating_sub(width_of(&content));
            spans.extend(content);
            if pad > 0 {
                spans.push(Span::new(&" ".repeat(pad)));
            }
        }
        if marker > 0 {
            spans.push(Span {
                text: format!(" {ELLIPSIS}"),
                tone: Some(Tone::Dim),
                ..Span::new("")
            });
        }
        RichLine { indent: 0, spans }
    };

    let divider = RichLine {
        indent: 0,
        spans: vec![Span {
            text: widths
                .iter()
                .map(|w| "─".repeat(*w))
                .collect::<Vec<_>>()
                .join("─┼─"),
            tone: Some(Tone::Dim),
            ..Span::new("")
        }],
    };

    let mut out = vec![line(&cells[0], true), divider];
    for r in &cells[1..] {
        out.push(line(r, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[RichLine]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                format!(
                    "{}{}",
                    " ".repeat(l.indent),
                    l.spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join("")
                )
            })
            .collect()
    }

    fn widest(lines: &[RichLine]) -> usize {
        lines
            .iter()
            .map(|l| l.indent + l.spans.iter().map(|s| text_width(&s.text)).sum::<usize>())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn no_row_is_wider_than_the_width_it_was_given() {
        let md = [
            "# A heading that runs on well past the edge of a narrow terminal window",
            "",
            "A paragraph with **bold** and a https://example.com/a/very/long/url/that/cannot/wrap link.",
            "",
            "- a bullet whose text is much longer than the window and therefore has to wrap",
            "",
            "> a quoted line that is also far too long to fit in the space available here",
            "",
            "| col | another column | third |",
            "| --- | --- | --- |",
            "| a value | a much longer value than fits | x |",
            "",
            "```sh",
            "gh pr create --title 'a command line far longer than the terminal is wide'",
            "```",
        ]
        .join("\n");
        for width in [24usize, 40, 60, 80] {
            assert!(
                widest(&markdown_lines(&md, width)) <= width,
                "width {width}"
            );
        }
    }

    #[test]
    fn a_deeply_nested_list_item_never_draws_wider_than_the_width() {
        for width in [8usize, 12, 20, 40] {
            for depth in 0..=24usize {
                let md = format!(
                    "{}- item text that is long enough to wrap",
                    "  ".repeat(depth)
                );
                let lines = markdown_lines(&md, width);
                assert!(widest(&lines) <= width, "width {width} depth {depth}");
                // Clamping the indent must not swallow the item.
                let joined: String = plain(&lines)
                    .join("")
                    .chars()
                    .filter(|c| *c != '•' && !c.is_whitespace())
                    .collect();
                assert_eq!(joined, "itemtextthatislongenoughtowrap");
            }
        }
    }

    #[test]
    fn a_rendered_row_is_exactly_one_row() {
        let lines = markdown_lines("one\n\ntwo\n\n```\na\nb\n```", 40);
        for line in &lines {
            for span in &line.spans {
                assert!(!span.text.contains('\n'));
            }
        }
    }

    #[test]
    fn emphasis_becomes_attributes_and_the_markers_are_gone() {
        let lines = markdown_lines("say **loud** and *soft* and `code`", 60);
        assert_eq!(plain(&lines)[0], "say loud and soft and code");
        let spans = &lines[0].spans;
        assert_eq!(
            spans.iter().find(|s| s.bold).map(|s| s.text.as_str()),
            Some("loud")
        );
        assert_eq!(
            spans.iter().find(|s| s.italic).map(|s| s.text.as_str()),
            Some("soft")
        );
        assert_eq!(
            spans.iter().find(|s| s.code).map(|s| s.text.as_str()),
            Some("code")
        );
    }

    #[test]
    fn a_star_inside_inline_code_does_not_open_emphasis() {
        let lines = markdown_lines("run `ls *.ts` now", 60);
        assert_eq!(plain(&lines)[0], "run ls *.ts now");
        assert!(!lines[0].spans.iter().any(|s| s.italic));
    }

    #[test]
    fn an_unmatched_marker_is_left_as_literal_text() {
        assert_eq!(
            plain(&markdown_lines("2 * 3 = 6 and a lone ` tick", 60)),
            vec!["2 * 3 = 6 and a lone ` tick"]
        );
    }

    #[test]
    fn an_italic_body_may_end_on_the_other_marker() {
        for (input, body) in [
            ("*a_*", "a_"),
            ("*a b_*", "a b_"),
            ("_a b*_", "a b*"),
            ("_a*_", "a*"),
        ] {
            let lines = markdown_lines(input, 40);
            assert_eq!(
                lines[0]
                    .spans
                    .iter()
                    .find(|s| s.italic)
                    .map(|s| s.text.as_str()),
                Some(body),
                "input {input:?}"
            );
        }
        // Unchanged neighbours from the TS oracle.
        assert_eq!(plain(&markdown_lines("*a *b*", 40)), vec!["*a b"]);
        assert_eq!(plain(&markdown_lines("_a_b_", 40)), vec!["_a_b_"]);
        assert_eq!(plain(&markdown_lines("*a*b*", 40)), vec!["*a*b*"]);
    }

    #[test]
    fn an_escaped_marker_survives_as_the_character_it_escaped() {
        assert_eq!(
            plain(&markdown_lines("literally \\*stars\\*", 60)),
            vec!["literally *stars*"]
        );
    }

    #[test]
    fn a_link_keeps_its_target() {
        let lines = markdown_lines("see [the docs](https://example.com/d)", 60);
        assert!(plain(&lines)[0].contains("the docs"));
        assert!(plain(&lines)[0].contains("https://example.com/d"));
    }

    #[test]
    fn lists_get_a_bullet_a_hanging_indent_and_keep_their_numbering() {
        let rows = plain(&markdown_lines("- alpha\n- beta\n  - nested", 40));
        assert_eq!(rows[0], "• alpha");
        assert_eq!(rows[2], "  • nested");
        assert_eq!(
            plain(&markdown_lines("1. one\n2. two", 40)),
            vec!["1. one", "2. two"]
        );
    }

    #[test]
    fn a_wrapped_list_item_lines_up_under_its_own_text() {
        let rows = plain(&markdown_lines("- alpha beta gamma delta epsilon", 16));
        assert_eq!(rows[0], "• alpha beta");
        assert!(rows[1].starts_with("  "));
        assert_eq!(rows[1].trim(), "gamma delta");
    }

    #[test]
    fn fenced_code_is_truncated_never_re_wrapped() {
        let rows = plain(&markdown_lines(
            &format!("```\n{}\n```", "gh pr create --title x".repeat(4)),
            30,
        ));
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ends_with('…'));
    }

    #[test]
    fn the_fence_markers_themselves_are_not_printed() {
        assert_eq!(plain(&markdown_lines("```bash\nls\n```", 40)), vec![" ls"]);
    }

    #[test]
    fn an_unterminated_fence_still_renders_its_body() {
        assert_eq!(plain(&markdown_lines("```\nls -la", 40)), vec![" ls -la"]);
    }

    #[test]
    fn a_table_gets_a_header_a_divider_and_one_row_per_record() {
        let rows = plain(&markdown_lines(
            "| name | count |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |",
            40,
        ));
        assert_eq!(rows.len(), 4);
        assert!(rows[1].contains('┼'));
        assert!(rows[2].contains("alpha"));
        assert!(rows[3].contains("beta"));
    }

    #[test]
    fn a_table_too_wide_to_fit_truncates_cells() {
        let md = format!(
            "| a | b |\n| --- | --- |\n| {} | {} |",
            "x".repeat(60),
            "y".repeat(60)
        );
        let lines = markdown_lines(&md, 30);
        assert!(widest(&lines) <= 30);
        assert!(plain(&lines)[2].contains('…'));
    }

    #[test]
    fn headings_lose_their_hashes_and_keep_their_words() {
        assert_eq!(
            plain(&markdown_lines("## Release notes", 40)),
            vec!["Release notes"]
        );
        assert!(markdown_lines("## Release notes", 40)[0].spans[0].bold);
    }

    #[test]
    fn a_horizontal_rule_fills_the_width_exactly() {
        assert_eq!(plain(&markdown_lines("---", 30))[0], "─".repeat(30));
    }

    #[test]
    fn blank_lines_are_preserved_as_blank_rows() {
        assert_eq!(plain(&markdown_lines("a\n\nb", 40)), vec!["a", "", "b"]);
    }

    #[test]
    fn block_regexes_use_the_javascript_classes() {
        // JS `\w` is ASCII: a fence info string with a non-ASCII letter is
        // not a fence opener in TS.
        assert!(!re_fence().is_match("```caf\u{e9}"));
        assert!(re_fence().is_match("```cafe"));
        // JS `\d` is ASCII: Arabic-Indic digits do not start a list item.
        assert!(!re_list().is_match("\u{663}. item"));
        assert!(re_list().is_match("3. item"));
        // JS `\s` includes U+FEFF but not U+0085.
        assert!(re_quote().is_match("\u{FEFF}> quoted"));
        assert!(!re_quote().is_match("\u{85}> quoted"));
        assert!(!re_heading().is_match("#\u{85}title"));
    }

    #[test]
    fn trim_follows_javascript_whitespace() {
        assert_eq!(js_trim("\u{FEFF} hi \u{FEFF}"), "hi");
        assert_eq!(js_trim("\u{85}hi\u{85}"), "\u{85}hi\u{85}");
        // A line of only U+FEFF is blank in TS (and so is an empty row).
        let rows = markdown_lines("\u{FEFF}", 20);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].spans.is_empty());
    }

    #[test]
    fn wrap_break_trailing_trim_follows_javascript_whitespace() {
        // TS: `last.text.replace(/\s+$/, "")` — NEL is not `\s` (kept), BOM is.
        assert_eq!(plain(&markdown_lines("a\u{85}", 20)), vec!["a\u{85}"]);
        assert_eq!(plain(&markdown_lines("a\u{FEFF}", 20)), vec!["a"]);
    }

    #[test]
    fn a_pipe_is_only_escaped_by_an_even_single_backslash() {
        // TS splits on /(?<!\\)\|/: the immediately preceding character only.
        assert_eq!(split_row("a\\|b").len(), 1);
        assert_eq!(split_row("a|b").len(), 2);
    }

    #[test]
    fn plain_prose_is_unchanged_apart_from_wrapping() {
        assert_eq!(
            plain(&markdown_lines("just a sentence.", 40)),
            vec!["just a sentence."]
        );
    }

    #[test]
    fn the_same_input_at_the_same_width_renders_the_same_rows() {
        let md = "# h\n\n- a\n- b\n\n| x | y |\n| - | - |\n| 1 | 2 |";
        assert_eq!(markdown_lines(md, 44), markdown_lines(md, 44));
    }

    #[test]
    fn attributes_survive_a_wrap() {
        let rows = wrap_spans(&inline_spans("**alpha beta gamma**"), 12);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.iter().all(|s| s.bold)));
    }

    #[test]
    fn a_word_longer_than_the_row_is_hard_split() {
        let rows = wrap_spans(&[Span::new(&"x".repeat(25))], 10);
        let lengths: Vec<usize> = rows.iter().map(|r| r[0].text.chars().count()).collect();
        assert_eq!(lengths, vec![10, 10, 5]);
    }

    #[test]
    fn the_widest_column_gives_up_space_first() {
        assert_eq!(fit_columns(&[5, 40, 6], 30), vec![5, 19, 6]);
    }

    #[test]
    fn no_column_is_shrunk_below_three_columns_of_content() {
        assert_eq!(fit_columns(&[10, 10], 4), vec![3, 3]);
    }

    #[test]
    fn wide_glyphs_do_not_overflow_the_window() {
        for width in [12usize, 20, 33] {
            let lines = markdown_lines(&"界".repeat(30), width);
            assert!(widest(&lines) <= width, "width {width}");
        }
    }

    #[test]
    fn emoji_and_combining_marks_are_measured_not_counted() {
        assert!(widest(&markdown_lines(&"🙂".repeat(20), 20)) <= 20);
        // Twelve base letters plus twelve combining acutes: twelve columns.
        let composed = "e\u{0301}".repeat(12);
        assert_eq!(plain(&markdown_lines(&composed, 20)), vec![composed]);
    }

    #[test]
    fn a_wide_glyph_word_longer_than_the_row_is_split_on_a_column_boundary() {
        let rows = wrap_spans(&[Span::new(&"界".repeat(6))], 5);
        let widths: Vec<usize> = rows
            .iter()
            .map(|r| text_width(&r.iter().map(|s| s.text.as_str()).collect::<String>()))
            .collect();
        assert_eq!(widths, vec![4, 4, 4]);
    }

    #[test]
    fn a_table_with_more_columns_than_the_viewport_can_hold_still_fits() {
        let wide = [
            "| a | b | c | d | e | f |",
            "| - | - | - | - | - | - |",
            "| 111 | 222 | 333 | 444 | 555 | 666 |",
        ]
        .join("\n");
        for width in [12usize, 20, 24, 30, 33, 60] {
            assert!(
                widest(&markdown_lines(&wide, width)) <= width,
                "width {width}"
            );
        }
    }

    #[test]
    fn dropped_columns_are_admitted_with_an_ellipsis() {
        let wide = [
            "| a | b | c | d | e | f |",
            "| - | - | - | - | - | - |",
            "| 111 | 222 | 333 | 444 | 555 | 666 |",
        ]
        .join("\n");
        let rows = plain(&markdown_lines(&wide, 24));
        assert!(rows[0].contains('…'));
        assert!(!rows[0].contains('f'));
        assert!(plain(&markdown_lines(&wide, 60))[0].contains('f'));
    }

    #[test]
    fn fittable_columns_counts_what_fits_at_the_cell_floor_plus_separators() {
        assert_eq!(fittable_columns(6, 33), 6);
        assert_eq!(fittable_columns(6, 32), 5);
        assert_eq!(fittable_columns(6, 20), 3);
        assert_eq!(fittable_columns(6, 8), 1);
        assert_eq!(fittable_columns(2, 200), 2);
        assert_eq!(fittable_columns(6, 1), 1);
    }

    #[test]
    fn an_empty_string_has_no_graphemes() {
        assert!(graphemes("").is_empty());
        assert_eq!(graphemes("ab"), vec!["a", "b"]);
    }

    #[test]
    fn control_and_default_ignorable_chars_take_no_columns() {
        assert_eq!(text_width("a\tb"), 2);
        assert_eq!(text_width("a\u{1b}b"), 2);
        assert_eq!(text_width("a\u{200b}b"), 2);
        assert_eq!(text_width("ab"), 2);
    }

    #[test]
    fn js_whitespace_matches_the_ecmascript_set() {
        for c in [
            ' ', '\t', '\n', '\u{00a0}', '\u{2000}', '\u{3000}', '\u{feff}',
        ] {
            assert!(js_space(c), "U+{:04X}", c as u32);
        }
        for c in ['\u{0085}', 'a', '\u{200b}'] {
            assert!(!js_space(c), "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn a_fence_closer_must_be_contiguous() {
        assert!(is_fence_closer("```", '`'));
        assert!(is_fence_closer("  ```  ", '`'));
        assert!(!is_fence_closer("` ` `", '`'));
        assert!(!is_fence_closer("``` x", '`'));
    }
}

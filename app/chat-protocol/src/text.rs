//! White space as JavaScript sees it: today's app is written in it, and both
//! sides must cut a name or a message at the same place.

/// ECMAScript `\s`: Unicode white space except U+0085 (NEL), plus U+FEFF.
pub fn is_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `String.prototype.trim`: ECMAScript white space and line terminators.
/// Not Rust's `trim`, which also strips U+0085 and keeps U+FEFF.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

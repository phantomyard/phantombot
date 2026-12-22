//! JSC-exact `JSON.parse` for ports that surface its value and its errors.
//!
//! Valid JSON is parsed by serde. When serde rejects the text, a small parser
//! reproduces JavaScriptCore's `JSON.parse` as Bun runs it: the value it
//! accepts and the `JSON Parse error: ...` wording it reports for text it
//! rejects, byte for byte. That covers the JS-accepted edges serde refuses
//! (a lone `\uD800` surrogate escape, `1e400` → Infinity) and the lexer's
//! two punctuation classes (Unexpected vs Unrecognized token) and identifier
//! rules.

use serde_json::{Map, Number, Value};

/// Nesting cap for the fallback parser. serde rejects past 128 levels and
/// falls through to here, so this parser must bound its own recursion: an
/// input of ~100k `[` would otherwise overflow an 8 MB Rust stack and abort
/// the process (an uncatchable crash from reading a config file). Bun parses
/// deeper nesting, so this only rejects inputs no real config has.
const MAX_DEPTH: usize = 256;

/// `JSON.parse` as Bun's JavaScriptCore runs it: valid JSON is parsed by
/// serde; anything else goes through the JSC-faithful parser, which returns
/// the JS value or JSC's `JSON Parse error: ...` wording.
pub fn json_parse(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<Value>(text) {
        Ok(v) => Ok(v),
        Err(_) => {
            let mut p = JscParser {
                b: text.as_bytes(),
                i: 0,
                text,
                depth: 0,
            };
            p.parse_document()
                .map_err(|e| format!("JSON Parse error: {e}"))
        }
    }
}

struct JscParser<'a> {
    b: &'a [u8],
    i: usize,
    text: &'a str,
    depth: usize,
}

impl<'a> JscParser<'a> {
    fn char_at(&self, at: usize) -> char {
        self.text[at..].chars().next().unwrap_or('\u{FFFD}')
    }

    fn skip_ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn parse_document(&mut self) -> Result<Value, String> {
        self.skip_ws();
        let v = self.parse_value()?;
        self.skip_ws();
        if self.i < self.b.len() {
            // JSC lexes the token after the value before its generic failure,
            // so a lexer error there wins (`trueé` → Unrecognized token 'é').
            self.peek_token_error()?;
            return Err("Unable to parse JSON string".into());
        }
        Ok(v)
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Unexpected EOF".into());
        };
        match c {
            b'"' => self.parse_string().map(Value::String),
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'\'' => Err("Single quotes (') are not allowed in JSON".into()),
            // JSC's "Unexpected token" class.
            b';' | b'=' | b'(' | b')' | b',' | b'.' | b':' | b'}' | b']' => {
                Err(format!("Unexpected token '{}'", c as char))
            }
            // JSC's "Unrecognized token" class: `+ ! # % & * / < > ? @ \ ^ ` | ~`.
            b'+' => Err("Unrecognized token '+'".into()),
            // Only ASCII [A-Za-z_$] starts an identifier; a non-ASCII byte is
            // one Unrecognized character (never an identifier run).
            _ if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => self.parse_literal(),
            _ => Err(format!("Unrecognized token '{}'", self.char_at(self.i))),
        }
    }

    fn parse_literal(&mut self) -> Result<Value, String> {
        for (lit, val) in [
            ("true", Value::Bool(true)),
            ("false", Value::Bool(false)),
            ("null", Value::Null),
        ] {
            if self.b[self.i..].starts_with(lit.as_bytes()) {
                self.i += lit.len();
                return Ok(val);
            }
        }
        let start = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' {
                self.i += 1;
            } else {
                break;
            }
        }
        let ident = &self.text[start..self.i];
        Err(format!("Unexpected identifier \"{ident}\""))
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
            match self.b.get(self.i) {
                Some(c) if c.is_ascii_digit() => {}
                _ => return Err("Invalid number".into()),
            }
        }
        if self.b.get(self.i) == Some(&b'0') {
            self.i += 1;
        } else {
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            let digits = self.i;
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == digits {
                return Err("Invalid digits after decimal point".into());
            }
        }
        // JSC only consumes the exponent when digits follow: `[1e]` ends the
        // number at `1` and the container then reports `Expected ']'`.
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            let mut j = self.i + 1;
            if matches!(self.b.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            let digits = j;
            while matches!(self.b.get(j), Some(c) if c.is_ascii_digit()) {
                j += 1;
            }
            if j > digits {
                self.i = j;
            }
        }
        let txt = &self.text[start..self.i];
        if let Ok(n) = txt.parse::<i64>() {
            return Ok(Value::Number(n.into()));
        }
        if let Ok(n) = txt.parse::<u64>() {
            return Ok(Value::Number(n.into()));
        }
        let f: f64 = txt.parse().unwrap_or(f64::NAN);
        // JS parses `1e400` as Infinity; serde_json::Value has no non-finite
        // number, so it is Null here rather than an error (the value only
        // reaches this parser when serde rejected the text).
        Ok(Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unterminated string".into());
            };
            if c == b'"' {
                self.i += 1;
                return Ok(out);
            }
            if c == b'\\' {
                self.i += 1;
                let Some(&e) = self.b.get(self.i) else {
                    return Err("Unterminated string".into());
                };
                match e {
                    b'"' => {
                        out.push('"');
                        self.i += 1;
                    }
                    b'\\' => {
                        out.push('\\');
                        self.i += 1;
                    }
                    b'/' => {
                        out.push('/');
                        self.i += 1;
                    }
                    b'b' => {
                        out.push('\u{8}');
                        self.i += 1;
                    }
                    b'f' => {
                        out.push('\u{c}');
                        self.i += 1;
                    }
                    b'n' => {
                        out.push('\n');
                        self.i += 1;
                    }
                    b'r' => {
                        out.push('\r');
                        self.i += 1;
                    }
                    b't' => {
                        out.push('\t');
                        self.i += 1;
                    }
                    b'u' => {
                        let u = self.read_u16_escape()?;
                        if (0xD800..=0xDBFF).contains(&u) {
                            // A high surrogate pairs with an immediately
                            // following \uD800-\uDFFF escape in JS. Rust's
                            // String cannot hold a lone surrogate, so an
                            // unpaired one becomes U+FFFD (JS keeps the code
                            // unit; the text stays valid UTF-8 here).
                            if self.b.get(self.i) == Some(&b'\\')
                                && self.b.get(self.i + 1) == Some(&b'u')
                            {
                                let save = self.i;
                                self.i += 1; // at 'u'
                                match self.read_u16_escape() {
                                    Ok(v) if (0xDC00..=0xDFFF).contains(&v) => {
                                        let cp = 0x10000
                                            + (((u as u32) - 0xD800) << 10)
                                            + ((v as u32) - 0xDC00);
                                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                    }
                                    Ok(_) => {
                                        out.push('\u{FFFD}');
                                        self.i = save;
                                    }
                                    Err(e) => return Err(e),
                                }
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else if (0xDC00..=0xDFFF).contains(&u) {
                            out.push('\u{FFFD}');
                        } else {
                            out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => return Err(format!("Invalid escape character {}", self.char_at(self.i))),
                }
            } else if c < 0x20 {
                return Err("Unterminated string".into());
            } else {
                let ch = self.char_at(self.i);
                out.push(ch);
                self.i += ch.len_utf8();
            }
        }
    }

    /// `self.i` points at `u` in `\uXXXX`; returns the 16-bit code unit and
    /// advances past the four hex digits.
    fn read_u16_escape(&mut self) -> Result<u16, String> {
        let hex = self.i + 1;
        // JS reads 4 UTF-16 code units here, and its error quotes them
        // verbatim: a multi-byte character among them must neither panic the
        // byte slice nor change the wording (an unpaired surrogate becomes
        // U+FFFD through `from_utf16_lossy`, as JSC prints it).
        let units: Vec<u16> = self.text[hex..].encode_utf16().take(4).collect();
        if units.len() < 4 {
            return Err("\\u must be followed by 4 hex digits".into());
        }
        let is_hex = units
            .iter()
            .all(|u| *u < 0x80 && (*u as u8 as char).is_ascii_hexdigit());
        if !is_hex {
            let got = String::from_utf16_lossy(&units);
            return Err(format!("\"\\u{got}\" is not a valid unicode escape"));
        }
        let mut val = 0u16;
        for u in &units {
            let digit = (*u as u8 as char).to_digit(16).unwrap_or(0) as u16;
            val = (val << 4) | digit;
        }
        self.i = hex + 4;
        Ok(val)
    }

    /// Classify the token starting at `self.i` without consuming it: `Err` is
    /// JSC's lexer-level error (the token-level error wins over the container's
    /// `Expected ']'` / `Expected '}'`), `Ok` means the token lexes fine.
    fn peek_token_error(&mut self) -> Result<(), String> {
        let save = self.i;
        let res = self.lex_token_check();
        self.i = save;
        res
    }

    fn lex_token_check(&mut self) -> Result<(), String> {
        let Some(&c) = self.b.get(self.i) else {
            return Ok(());
        };
        match c {
            b'"' => {
                self.parse_string()?;
                Ok(())
            }
            b'\'' => Err("Single quotes (') are not allowed in JSON".into()),
            b'-' | b'0'..=b'9' => {
                self.parse_number()?;
                Ok(())
            }
            b'+' => Err("Unrecognized token '+'".into()),
            b'{' | b'[' | b';' | b'=' | b'(' | b')' | b',' | b'.' | b':' | b'}' | b']' => Ok(()),
            _ if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => Ok(()),
            _ => Err(format!("Unrecognized token '{}'", self.char_at(self.i))),
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("Maximum nesting depth exceeded".into());
        }
        Ok(())
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.enter()?;
        let r = self.parse_object_inner();
        self.depth -= 1;
        r
    }

    fn parse_object_inner(&mut self) -> Result<Value, String> {
        self.i += 1;
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Expected '}'".into());
        };
        if c == b'}' {
            self.i += 1;
            return Ok(Value::Object(Map::new()));
        }
        let mut map = Map::new();
        let mut first = true;
        loop {
            self.skip_ws();
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unexpected EOF".into());
            };
            if c != b'"' {
                if c == b'\'' {
                    return Err("Single quotes (') are not allowed in JSON".into());
                }
                // `{!}` → Unrecognized token '!'; `{1:2}` → Expected '}'.
                self.peek_token_error()?;
                return Err(if first {
                    "Expected '}'".into()
                } else {
                    "Property name must be a string literal".into()
                });
            }
            first = false;
            let key = self.parse_string()?;
            self.skip_ws();
            if self.b.get(self.i) != Some(&b':') {
                // JSC lexes the token after the key before reporting the
                // missing colon: `{"a" !}` is `Unrecognized token '!'`.
                self.peek_token_error()?;
                return Err("Expected ':' before value in object property definition".into());
            }
            self.i += 1;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Unexpected EOF".into()),
                Some(b'}') => return Err("Unexpected token '}'".into()),
                _ => {}
            }
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected '}'".into()),
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Object(map));
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws();
                    if self.i >= self.b.len() {
                        return Err("Property name must be a string literal".into());
                    }
                }
                _ => {
                    self.peek_token_error()?;
                    return Err("Expected '}'".into());
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.enter()?;
        let r = self.parse_array_inner();
        self.depth -= 1;
        r
    }

    fn parse_array_inner(&mut self) -> Result<Value, String> {
        self.i += 1;
        self.skip_ws();
        match self.b.get(self.i) {
            None => return Err("Unexpected EOF".into()),
            Some(b']') => {
                self.i += 1;
                return Ok(Value::Array(Vec::new()));
            }
            _ => {}
        }
        let mut items = Vec::new();
        loop {
            let v = self.parse_value()?;
            items.push(v);
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected ']'".into()),
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Array(items));
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws();
                    match self.b.get(self.i) {
                        None => return Err("Unexpected EOF".into()),
                        Some(b']') => {
                            return Err("Unexpected comma at the end of array expression".into())
                        }
                        _ => {}
                    }
                }
                _ => {
                    self.peek_token_error()?;
                    return Err("Expected ']'".into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::json_parse;
    use serde_json::json;

    #[test]
    fn unparseable_json_reports_bun_jsc_wording() {
        let cases = [
            ("", "JSON Parse error: Unexpected EOF"),
            ("  \n", "JSON Parse error: Unexpected EOF"),
            (
                "not json",
                "JSON Parse error: Unexpected identifier \"not\"",
            ),
            ("tru", "JSON Parse error: Unexpected identifier \"tru\""),
            ("[", "JSON Parse error: Unexpected EOF"),
            ("{", "JSON Parse error: Expected '}'"),
            (
                "[1,]",
                "JSON Parse error: Unexpected comma at the end of array expression",
            ),
            ("[1 2]", "JSON Parse error: Expected ']'"),
            ("[\"a\"", "JSON Parse error: Expected ']'"),
            ("{\"result\":}", "JSON Parse error: Unexpected token '}'"),
            (
                "{\"a\":1,}",
                "JSON Parse error: Property name must be a string literal",
            ),
            (
                "{\"a\":1,",
                "JSON Parse error: Property name must be a string literal",
            ),
            (
                "[true,fals]",
                "JSON Parse error: Unexpected identifier \"fals\"",
            ),
            ("{\"a\":1", "JSON Parse error: Expected '}'"),
            (
                "{\"a\" 1}",
                "JSON Parse error: Expected ':' before value in object property definition",
            ),
            (
                "{\"a\": tru}",
                "JSON Parse error: Unexpected identifier \"tru\"",
            ),
            ("{1:2}", "JSON Parse error: Expected '}'"),
            (
                "{'a':1}",
                "JSON Parse error: Single quotes (') are not allowed in JSON",
            ),
            ("+1", "JSON Parse error: Unrecognized token '+'"),
            ("-", "JSON Parse error: Invalid number"),
            ("1.", "JSON Parse error: Invalid digits after decimal point"),
            ("01", "JSON Parse error: Unable to parse JSON string"),
            ("\"abc", "JSON Parse error: Unterminated string"),
            ("\"\\x\"", "JSON Parse error: Invalid escape character x"),
            (
                "\"\\u12\"",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            (
                "\"\\u123g\"",
                "JSON Parse error: \"\\u123g\" is not a valid unicode escape",
            ),
            // Multi-byte characters after \u: JS counts 4 UTF-16 units, not
            // bytes; the message quotes them and never panics.
            (
                "\"\\u123\u{e9}\"",
                "JSON Parse error: \"\\u123\u{e9}\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\u{e9}\"",
                "JSON Parse error: \"\\u12\u{e9}\"\" is not a valid unicode escape",
            ),
            (
                "\"\\u123\u{1F600}\"",
                "JSON Parse error: \"\\u123\u{FFFD}\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\\u00e9\"",
                "JSON Parse error: \"\\u12\\u\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\u{e9}",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            (
                "\"\\u123",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            ("\"\\u1234", "JSON Parse error: Unterminated string"),
            ("{} {}", "JSON Parse error: Unable to parse JSON string"),
            ("nullx", "JSON Parse error: Unable to parse JSON string"),
        ];
        for (text, expected) in cases {
            let err = json_parse(text).unwrap_err();
            assert_eq!(err, expected, "{text:?}");
        }
    }

    #[test]
    fn punctuation_uses_jscs_two_token_classes() {
        // Unexpected token: ; = ( ) , . : } ]
        for c in [";", "=", "(", ")", ",", ".", ":", "}", "]"] {
            let err = json_parse(c).unwrap_err();
            assert_eq!(
                err,
                format!("JSON Parse error: Unexpected token '{c}'"),
                "{c}"
            );
        }
        // Unrecognized token: ! # % & * / < > ? @ \ ^ ` | ~ +
        for c in [
            "!", "#", "%", "&", "*", "/", "<", ">", "?", "@", "\\", "^", "`", "|", "~", "+",
        ] {
            let err = json_parse(c).unwrap_err();
            assert_eq!(
                err,
                format!("JSON Parse error: Unrecognized token '{c}'"),
                "{c}"
            );
        }
        assert_eq!(
            json_parse("!x").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("@x").unwrap_err(),
            "JSON Parse error: Unrecognized token '@'"
        );
        assert_eq!(
            json_parse("\\x").unwrap_err(),
            "JSON Parse error: Unrecognized token '\\'"
        );
        assert_eq!(json_parse("[\"!\"]").unwrap(), json!(["!"]));
        assert_eq!(
            json_parse("{\"a\":!}").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("{!}").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("{\"a\":1, !}").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("{\"a\":1, 2}").unwrap_err(),
            "JSON Parse error: Property name must be a string literal"
        );
        assert_eq!(
            json_parse("{\"a\":1,}").unwrap_err(),
            "JSON Parse error: Property name must be a string literal"
        );
        assert_eq!(
            json_parse("{,}").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
    }

    #[test]
    fn non_ascii_is_one_unrecognized_token_not_an_identifier() {
        assert_eq!(
            json_parse("éx").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        assert_eq!(
            json_parse("中x").unwrap_err(),
            "JSON Parse error: Unrecognized token '中'"
        );
        assert_eq!(
            json_parse("[1, é]").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        assert_eq!(
            json_parse("noté").unwrap_err(),
            "JSON Parse error: Unexpected identifier \"not\""
        );
        assert_eq!(
            json_parse("trueé").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        assert_eq!(
            json_parse("[1, é]").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        // Non-ASCII whitespace is not JSON whitespace mid-document.
        for ws in ['\u{a0}', '\u{85}', '\u{3000}', '\u{2028}'] {
            let text = format!("[1,{ws}]");
            assert_eq!(
                json_parse(&text).unwrap_err(),
                format!("JSON Parse error: Unrecognized token '{ws}'"),
                "{ws:?}"
            );
        }
        // $ and _ do start identifiers.
        assert_eq!(
            json_parse("$x").unwrap_err(),
            "JSON Parse error: Unexpected identifier \"$x\""
        );
        assert_eq!(
            json_parse("_x").unwrap_err(),
            "JSON Parse error: Unexpected identifier \"_x\""
        );
    }

    #[test]
    fn a_trailing_exponent_letter_does_not_consume_the_number() {
        assert_eq!(
            json_parse("[1e]").unwrap_err(),
            "JSON Parse error: Expected ']'"
        );
        assert_eq!(
            json_parse("[1e+]").unwrap_err(),
            "JSON Parse error: Expected ']'"
        );
        assert_eq!(
            json_parse("{\"a\":1e}").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
        assert_eq!(
            json_parse("{\"a\":1e+ }").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
        assert_eq!(
            json_parse("1e").unwrap_err(),
            "JSON Parse error: Unable to parse JSON string"
        );
        assert_eq!(
            json_parse("1e+").unwrap_err(),
            "JSON Parse error: Unable to parse JSON string"
        );
        assert_eq!(json_parse("[1e+2]").unwrap()[0].as_f64(), Some(100.0));
        assert_eq!(json_parse("[1E2]").unwrap()[0].as_f64(), Some(100.0));
        assert_eq!(
            json_parse("[1.]").unwrap_err(),
            "JSON Parse error: Invalid digits after decimal point"
        );
        assert_eq!(
            json_parse("[-]").unwrap_err(),
            "JSON Parse error: Invalid number"
        );
        assert_eq!(
            json_parse("[-x]").unwrap_err(),
            "JSON Parse error: Invalid number"
        );
        assert_eq!(
            json_parse("[01]").unwrap_err(),
            "JSON Parse error: Expected ']'"
        );
    }

    #[test]
    fn after_a_value_the_next_token_is_lexed_before_the_separator_error() {
        assert_eq!(
            json_parse("[1 !]").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("[1 \"]").unwrap_err(),
            "JSON Parse error: Unterminated string"
        );
        assert_eq!(
            json_parse("[1 ']").unwrap_err(),
            "JSON Parse error: Single quotes (') are not allowed in JSON"
        );
        assert_eq!(
            json_parse("[1 -]").unwrap_err(),
            "JSON Parse error: Invalid number"
        );
        assert_eq!(
            json_parse("[1 +]").unwrap_err(),
            "JSON Parse error: Unrecognized token '+'"
        );
        assert_eq!(
            json_parse("[1 1.]").unwrap_err(),
            "JSON Parse error: Invalid digits after decimal point"
        );
        assert_eq!(
            json_parse("[1 1e]").unwrap_err(),
            "JSON Parse error: Expected ']'"
        );
        assert_eq!(
            json_parse("[1 é]").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        // The colon position lexes the token too.
        assert_eq!(
            json_parse("{\"a\" !}").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("{\"a\" -}").unwrap_err(),
            "JSON Parse error: Invalid number"
        );
        assert_eq!(
            json_parse("{\"a\" \"}").unwrap_err(),
            "JSON Parse error: Unterminated string"
        );
        assert_eq!(
            json_parse("{\"a\" '}").unwrap_err(),
            "JSON Parse error: Single quotes (') are not allowed in JSON"
        );
        assert_eq!(
            json_parse("{\"a\" \u{e9}}").unwrap_err(),
            "JSON Parse error: Unrecognized token 'é'"
        );
        assert_eq!(
            json_parse("{\"a\"}").unwrap_err(),
            "JSON Parse error: Expected ':' before value in object property definition"
        );
        assert_eq!(
            json_parse("{\"a\" 1}").unwrap_err(),
            "JSON Parse error: Expected ':' before value in object property definition"
        );
        // Only a valid next token yields the separator error.
        for ok in [
            "[1 2]",
            "[1 e1]",
            "[1 truex]",
            "[1 null]",
            "[1 {]",
            "[1 .]",
            "[1 ;]",
            "[1 }]",
        ] {
            assert_eq!(
                json_parse(ok).unwrap_err(),
                "JSON Parse error: Expected ']'",
                "{ok}"
            );
        }
        assert_eq!(
            json_parse("{\"a\":1 \"b\":2}").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
        assert_eq!(
            json_parse("{\"a\":1 !}").unwrap_err(),
            "JSON Parse error: Unrecognized token '!'"
        );
        assert_eq!(
            json_parse("{\"a\":1 ]}").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
        assert_eq!(
            json_parse("{\"a\":1 null}").unwrap_err(),
            "JSON Parse error: Expected '}'"
        );
    }

    #[test]
    fn js_accepted_values_serde_rejects_still_parse() {
        // Lone surrogate escapes: JSON.parse accepts them; Rust strings cannot
        // hold one, so it becomes U+FFFD.
        assert_eq!(json_parse("\"\\uD800\"").unwrap(), json!("\u{FFFD}"));
        assert_eq!(
            json_parse("\"\\uD83D\\uD83D\"").unwrap(),
            json!("\u{FFFD}\u{FFFD}")
        );
        assert_eq!(json_parse("[\"\\ud800\"]").unwrap(), json!(["\u{FFFD}"]));
        assert_eq!(
            json_parse("{\"a\":\"\\ud800\"}").unwrap(),
            json!({"a": "\u{FFFD}"})
        );
        assert_eq!(json_parse("\"\\uDC00\"").unwrap(), json!("\u{FFFD}"));
        assert_eq!(json_parse("\"\\uD800x\"").unwrap(), json!("\u{FFFD}x"));
        // A real surrogate pair decodes to its scalar.
        assert_eq!(json_parse("\"\\uD800\\uDC00\"").unwrap(), json!("𐀀"));
        // Out-of-range exponents: Infinity in JS, Null here (serde_json has no
        // non-finite number).
        assert_eq!(json_parse("1e400").unwrap(), json!(null));
        assert_eq!(json_parse("-1e400").unwrap(), json!(null));
        assert_eq!(json_parse("[1e400]").unwrap(), json!([null]));
        assert_eq!(json_parse("1e-400").unwrap(), json!(0.0));
        // Big integers beyond i64/u64 take the float path as JS does.
        assert!(json_parse("123456789012345678901234567890").is_ok());
    }

    #[test]
    fn deeply_nested_input_errors_instead_of_overflowing_the_stack() {
        // serde rejects past 128 levels and hands the text to this parser;
        // without a depth bound, ~100k `[` overflows the stack and aborts.
        let err = json_parse(&"[".repeat(100_000)).unwrap_err();
        assert_eq!(err, "JSON Parse error: Maximum nesting depth exceeded");
        let err = json_parse(&"{\"a\":".repeat(50_000)).unwrap_err();
        assert_eq!(err, "JSON Parse error: Maximum nesting depth exceeded");
        // The cap is well past anything a real config nests.
        let depth_ok = format!("{}1{}", "[".repeat(50), "]".repeat(50));
        assert_eq!(json_parse(&depth_ok).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn valid_json_parses_and_bom_is_ignored() {
        assert_eq!(json_parse("{\"a\":1}").unwrap()["a"], 1);
        assert_eq!(json_parse("\u{feff}[1]").unwrap()[0], 1);
        assert!(json_parse("\u{feff}{")
            .unwrap_err()
            .starts_with("JSON Parse error: "));
    }
}

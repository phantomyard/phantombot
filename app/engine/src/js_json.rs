//! JSC-exact `JSON.parse` error wording for ports that surface the message.
//!
//! Valid JSON is parsed by serde. When the text is invalid, a small scanner
//! reproduces JavaScriptCore's `JSON Parse error: ...` text (the reference
//! engine runs under Bun) so ported error strings match the TS byte for byte.

use serde_json::Value;

/// `JSON.parse` as Bun's JavaScriptCore runs it: valid JSON is parsed by
/// serde; invalid JSON reports JSC's `JSON Parse error: ...` wording, so error
/// text built from it (`mcp.json is not valid JSON: ...`) matches the TS.
pub fn json_parse(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<Value>(text) {
        Ok(v) => Ok(v),
        Err(_) => Err(format!("JSON Parse error: {}", jsc_json_error(text))),
    }
}

/// Nesting cap for the error scanner. serde rejects past 128 levels and
/// falls through to here, so the scanner must bound its own recursion: an
/// input of ~100k `[` would otherwise overflow an 8 MB Rust stack and abort
/// the process (an uncatchable crash from reading a config file). Bun parses
/// deeper nesting, so this only rejects inputs no real config has.
const MAX_DEPTH: usize = 256;

fn jsc_json_error(text: &str) -> String {
    let mut p = JscParser {
        b: text.as_bytes(),
        i: 0,
        text,
        depth: 0,
    };
    if let Err(e) = p.parse_document() {
        return e;
    }
    // The scanner only runs after serde rejected the text; should it accept
    // what serde did not, keep JSC's top-level failure.
    "Unable to parse JSON string".to_string()
}

struct JscParser<'a> {
    b: &'a [u8],
    i: usize,
    text: &'a str,
    depth: usize,
}

impl<'a> JscParser<'a> {
    fn skip_ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn parse_document(&mut self) -> Result<(), String> {
        self.skip_ws();
        self.parse_value()?;
        self.skip_ws();
        if self.i < self.b.len() {
            return Err("Unable to parse JSON string".into());
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Unexpected EOF".into());
        };
        match c {
            b'"' => self.parse_string(),
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'\'' => Err("Single quotes (') are not allowed in JSON".into()),
            b'}' | b']' | b',' | b':' => Err(format!("Unexpected token '{}'", c as char)),
            b'+' => Err("Unrecognized token '+'".into()),
            _ if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 => {
                self.parse_literal()
            }
            _ => Err(format!("Unexpected token '{}'", c as char)),
        }
    }

    fn parse_literal(&mut self) -> Result<(), String> {
        for lit in ["true", "false", "null"] {
            if self.b[self.i..].starts_with(lit.as_bytes()) {
                self.i += lit.len();
                return Ok(());
            }
        }
        let start = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
                self.i += 1;
            } else {
                break;
            }
        }
        let ident = &self.text[start..self.i];
        Err(format!("Unexpected identifier \"{ident}\""))
    }

    fn parse_number(&mut self) -> Result<(), String> {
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
            let start = self.i;
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == start {
                return Err("Invalid digits after decimal point".into());
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let start = self.i;
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == start {
                return Err("Unable to parse JSON string".into());
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<(), String> {
        self.i += 1;
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unterminated string".into());
            };
            if c == b'"' {
                self.i += 1;
                return Ok(());
            }
            if c == b'\\' {
                self.i += 1;
                let Some(&e) = self.b.get(self.i) else {
                    return Err("Unterminated string".into());
                };
                match e {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 1,
                    b'u' => {
                        let hex = self.i + 1;
                        // JS reads 4 UTF-16 code units here, and its error
                        // quotes them verbatim: a multi-byte character among
                        // them must neither panic the byte slice nor change
                        // the wording (an unpaired surrogate becomes U+FFFD
                        // through `from_utf16_lossy`, as JSC prints it).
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
                        self.i = hex + 4;
                    }
                    other => return Err(format!("Invalid escape character {}", other as char)),
                }
            } else if c < 0x20 {
                return Err("Unterminated string".into());
            } else {
                self.i += 1;
            }
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("Maximum nesting depth exceeded".into());
        }
        Ok(())
    }

    fn parse_object(&mut self) -> Result<(), String> {
        self.enter()?;
        let r = self.parse_object_inner();
        self.depth -= 1;
        r
    }

    fn parse_object_inner(&mut self) -> Result<(), String> {
        self.i += 1;
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Expected '}'".into());
        };
        if c == b'}' {
            self.i += 1;
            return Ok(());
        }
        let mut first = true;
        loop {
            self.skip_ws();
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unexpected EOF".into());
            };
            if c != b'"' {
                return Err(if c == b'\'' {
                    "Single quotes (') are not allowed in JSON".into()
                } else if first {
                    "Expected '}'".into()
                } else {
                    "Property name must be a string literal".into()
                });
            }
            first = false;
            self.parse_string()?;
            self.skip_ws();
            if self.b.get(self.i) != Some(&b':') {
                return Err("Expected ':' before value in object property definition".into());
            }
            self.i += 1;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Unexpected EOF".into()),
                Some(b'}') => return Err("Unexpected token '}'".into()),
                _ => {}
            }
            self.parse_value()?;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected '}'".into()),
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws();
                    if self.i >= self.b.len() {
                        return Err("Property name must be a string literal".into());
                    }
                }
                _ => return Err("Expected '}'".into()),
            }
        }
    }

    fn parse_array(&mut self) -> Result<(), String> {
        self.enter()?;
        let r = self.parse_array_inner();
        self.depth -= 1;
        r
    }

    fn parse_array_inner(&mut self) -> Result<(), String> {
        self.i += 1;
        self.skip_ws();
        match self.b.get(self.i) {
            None => return Err("Unexpected EOF".into()),
            Some(b']') => {
                self.i += 1;
                return Ok(());
            }
            _ => {}
        }
        loop {
            self.parse_value()?;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected ']'".into()),
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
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
                _ => return Err("Expected ']'".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::json_parse;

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
    fn deeply_nested_input_errors_instead_of_overflowing_the_stack() {
        // serde rejects past 128 levels and hands the text to this scanner;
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

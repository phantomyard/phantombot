//! UTF-8 BOM handling for the editor settings files the ACP installers edit —
//! `src/connectors/acp/jsoncBom.ts`.
//!
//! Windows tools write a leading BOM: OpenCode Desktop, a PowerShell `>`
//! redirect, VS Code on `ENCODING_UTF8BOM`. `jsonc-parser` rejects it as
//! `InvalidSymbol` at offset 0, which turned the installer and the startup
//! reconcile into a silent no-op on that machine. Strip it for parse and edit,
//! then put it back on write, so the file keeps the encoding its owner gave it.

/// U+FEFF, the UTF-8 BOM as a character.
pub const BOM: &str = "\u{FEFF}";

/// `splitBom(text)`: the leading BOM (or empty) and the rest of the text.
pub fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix(BOM) {
        Some(body) => (BOM, body),
        None => ("", text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_leading_bom_off() {
        assert_eq!(split_bom("\u{FEFF}{}"), ("\u{FEFF}", "{}"));
        assert_eq!(split_bom("\u{FEFF}"), ("\u{FEFF}", ""));
    }

    #[test]
    fn leaves_plain_text_alone() {
        assert_eq!(split_bom("{\"a\": 1}"), ("", "{\"a\": 1}"));
        assert_eq!(split_bom(""), ("", ""));
    }

    #[test]
    fn strips_only_the_leading_bom() {
        assert_eq!(split_bom("x\u{FEFF}y"), ("", "x\u{FEFF}y"));
        assert_eq!(split_bom("\u{FEFF}\u{FEFF}x"), ("\u{FEFF}", "\u{FEFF}x"));
    }

    #[test]
    fn split_and_rejoin_is_the_original_text() {
        for text in ["\u{FEFF}{}", "{}", "", "\u{FEFF}a\u{FEFF}"] {
            let (bom, body) = split_bom(text);
            assert_eq!(format!("{bom}{body}"), text);
        }
    }
}

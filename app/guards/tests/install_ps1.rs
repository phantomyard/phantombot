//! Static guards for the Windows installer (`install.ps1`), ported from
//! `tests/install-ps1.test.ts`.
//!
//! install.ps1 only ever runs on Windows, so the Linux suite cannot execute
//! it — but the ways it broke in PR #539 are visible in the bytes, and every
//! one of them made the script unrunnable on a fresh Windows box (Windows
//! PowerShell 5.1):
//!
//!  1. `[switch]$DryRun` AND `[switch]$dryrun` — PowerShell identifiers are
//!     case-insensitive, so that is a DuplicateFormalParameter parse error and
//!     nothing in the script ever runs.
//!  2. No UTF-8 BOM — 5.1 decodes a BOM-less .ps1 as the ANSI codepage, so the
//!     banner's box-drawing glyphs became mojibake mid-string and the file
//!     failed to parse.
//!
//! The BOM has a second consequence, which is what these guards were extended
//! for: `Invoke-WebRequest` hands the BOM through to `iex` as a leading U+FEFF
//! character, and 5.1 then cannot parse the script at all — the `<#` opener is
//! lost, so the help text is parsed as code (`Unexpected token 'Clears' ...`)
//! and `[CmdletBinding()]` is no longer the first statement. No layout of the
//! script survives that (verified on 5.1.26100), so the documented one-liner
//! must strip the BOM itself — hence the assertions on README.md,
//! www/index.html and the script's own usage line below.
//!
//! CI also parses and dry-runs the script on windows-latest (see ci.yml);
//! these guards are the fast local mirror so the failure shows up before a
//! push.

use phantomyard_guards::{read, read_bytes};
use regex::Regex;

/// The one and only Windows install command we publish. Any doc that shows a
/// way to run install.ps1 from the network must show exactly this.
const ONE_LINER: &str = concat!(
    "iex ((iwr -useb https://raw.githubusercontent.com/phantomyard/phantombot/main/install.ps1)",
    ".Content.TrimStart([char]0xFEFF))"
);

const DOCS: [&str; 3] = ["README.md", "www/index.html", "install.ps1"];

#[test]
fn starts_with_a_utf8_bom_so_powershell_51_decodes_it_as_utf8() {
    let bytes = read_bytes("install.ps1");
    assert!(bytes.len() >= 3, "install.ps1 is empty");
    assert_eq!(&bytes[..3], &[0xef, 0xbb, 0xbf], "no UTF-8 BOM");
}

#[test]
fn declares_no_two_parameters_that_differ_only_in_case() {
    let text = read("install.ps1");
    let block = Regex::new(r"(?m)^param\(([\s\S]*?)^\)")
        .unwrap()
        .captures(&text)
        .unwrap_or_else(|| panic!("no param(...) block in install.ps1"));
    let names: Vec<String> = Regex::new(r"\$([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap()
        .captures_iter(&block[1])
        .map(|m| m[1].to_lowercase())
        .collect();
    assert!(!names.is_empty(), "no parameters found in the param block");
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        names.len(),
        "duplicate parameter names: {names:?}"
    );
}

#[test]
fn forces_utf8_console_output_before_drawing_the_banner() {
    let text = read("install.ps1");
    let encoding_at = text.find("[Console]::OutputEncoding");
    let banner_at = text.find("$phantomLines");
    assert!(encoding_at.is_some(), "no [Console]::OutputEncoding");
    assert!(banner_at.is_some(), "no $phantomLines banner");
    assert!(encoding_at.unwrap() < banner_at.unwrap());
}

#[test]
fn interpolates_bold_with_braces_so_it_cannot_swallow_the_next_word() {
    let text = read("install.ps1");
    // "$boldLearns ..." parses as a variable named `boldLearns`, which under
    // Set-StrictMode is a hard runtime error, not a cosmetic one.
    let bad = Regex::new(r"\$(bold|dim|reset|c\d+)[A-Za-z]").unwrap();
    assert!(
        !bad.is_match(&text),
        "unbraced $bold/$dim/$reset interpolation"
    );
}

#[test]
fn every_doc_publishes_the_bom_stripping_one_liner() {
    for doc in DOCS {
        assert!(
            read(doc).contains(ONE_LINER),
            "{doc} does not carry the BOM-stripping one-liner"
        );
    }
}

#[test]
fn no_doc_pipes_the_raw_download_into_iex() {
    // `iwr ... install.ps1 | iex` hands the BOM straight to the parser, which
    // is the exact command that failed for a user on a fresh Windows box. A
    // line that strips the BOM (`...install.ps1).Content.TrimStart(...)`) is
    // fine even though it also pipes the result into iex.
    let script = Regex::new(r"(?i)install\.ps1").unwrap();
    let piped = Regex::new(r"(?i)\|\s*iex").unwrap();
    for doc in DOCS {
        for line in read(doc).lines() {
            for m in script.find_iter(line) {
                let rest = &line[m.end()..];
                if piped.is_match(rest) && !rest.contains("TrimStart") {
                    panic!("{doc} pipes the raw download into iex: {}", line.trim());
                }
            }
        }
    }
}

#[test]
fn every_network_invocation_in_the_docs_strips_the_bom_first() {
    let iex = Regex::new(r"iex").unwrap();
    let url = Regex::new(r"raw\.githubusercontent\.com.*install\.ps1").unwrap();
    for doc in DOCS {
        for line in read(doc).lines() {
            if !iex.is_match(line) || !url.is_match(line) {
                continue;
            }
            assert!(
                line.contains("TrimStart([char]0xFEFF)"),
                "{doc}: network invocation without TrimStart: {}",
                line.trim()
            );
        }
    }
}

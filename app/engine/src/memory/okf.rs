//! The note parser the index writer uses (src/lib/okf.ts): YAML-subset
//! frontmatter, headings and links, never failing on real-world content.
//!
//! The regexes are the TypeScript ones with JavaScript's character classes
//! spelled out: JS `.` stops at \n, \r, U+2028 and U+2029 (Rust's stops only
//! at \n), JS `\s` is WhiteSpace + LineTerminator (U+FEFF in, U+0085 out),
//! and JS `\d` is ASCII.

use super::store::js_space;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// JS `.` without the `s` flag.
const DOT: &str = r"[^\n\r\u{2028}\u{2029}]";
/// JS `\s`.
const WS: &str = r"[\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn re(src: &str) -> Regex {
    Regex::new(&src.replace("<DOT>", DOT).replace("<WS>", WS)).expect("static regex")
}

static FRONTMATTER_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\A\u{FEFF}?---[ \t]*\r?\n((?s:.)*?)\r?\n---[ \t]*\r?\n?"));
static LINE_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"\r?\n"));
static KEY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\A([A-Za-z0-9_-]+)[ \t]*:[ \t]*(<DOT>*)\z"));
static ITEM_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\A[ \t]+-[ \t]+(<DOT>*)\z"));
static ATX_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\A#{1,6}[ \t]+(<DOT>+?)[ \t]*#*<WS>*\z"));
static SETEXT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\A(=+|-+)<WS>*\z"));
static WIKI_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\[\[([^\]|]+)(?:\|[^\]]*)?\]\]"));
static MD_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\[[^\]]*\]\(([^)]+)\)"));
static TITLE_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"<WS>+["']<DOT>*\z"#));
static EXTERNAL_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\A(https?:|mailto:|tel:|ftp:|#)"));
static TYPE_SEP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?:<WS>|_)+"));

/// `OkfDoc`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OkfDoc {
    pub title: String,
    pub kind: String,
    pub description: String,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub headings: Vec<String>,
    pub body: String,
    pub links: Vec<OkfLink>,
}

/// `OkfLink`: `wiki` for [[Wikilink]], `!wiki` (= "md") for [text](path).
#[derive(Debug, Clone, PartialEq)]
pub struct OkfLink {
    pub target: String,
    pub wiki: bool,
}

impl OkfLink {
    pub fn kind(&self) -> &'static str {
        if self.wiki {
            "wiki"
        } else {
            "md"
        }
    }
}

/// `OKF_TYPES`.
const OKF_TYPES: [&str; 13] = [
    "concept",
    "runbook",
    "procedure",
    "reference",
    "postmortem",
    "project",
    "person",
    "infrastructure",
    "index",
    "lesson",
    "decision",
    "norm",
    "account",
];

/// `OKF_TYPE_ALIASES`.
fn type_alias(t: &str) -> Option<&'static str> {
    Some(match t {
        "note" | "atomic-note" | "atomic" => "concept",
        "home" | "moc" => "index",
        "plan" | "project-plan" | "project-note" => "project",
        "troubleshooting" | "playbook" => "runbook",
        "incident-handover" | "incident" => "postmortem",
        "model-research" | "research" => "reference",
        "infra" => "infrastructure",
        "people" | "contact" => "person",
        _ => return None,
    })
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

fn slug(raw: &str) -> String {
    TYPE_SEP_RE
        .replace_all(&js_trim(raw).to_lowercase(), "-")
        .into_owned()
}

/// `normaliseOkfType`: canonical type, or "" when missing or unknown.
pub fn normalise_okf_type(raw: &str) -> &'static str {
    let t = slug(raw);
    if t.is_empty() {
        return "";
    }
    if let Some(c) = OKF_TYPES.iter().find(|c| **c == t) {
        return c;
    }
    type_alias(&t).unwrap_or("")
}

/// `indexedNoteType` (memoryIndex.ts): the canonical type, with the raw
/// spelling kept after it when the two differ.
pub fn indexed_note_type(raw: &str) -> String {
    let s = slug(raw);
    if s.is_empty() {
        return String::new();
    }
    let canonical = normalise_okf_type(&s);
    if canonical.is_empty() {
        return s;
    }
    if canonical == s {
        canonical.to_string()
    } else {
        format!("{canonical} {s}")
    }
}

/// One frontmatter value: a scalar or a list.
#[derive(Debug, Clone, PartialEq)]
pub enum Fm {
    Str(String),
    List(Vec<String>),
}

/// `parseOkf`.
pub fn parse_okf(raw: &str) -> OkfDoc {
    let (frontmatter, body) = split_frontmatter(raw);
    let fm = parse_frontmatter(frontmatter);
    let get = |k: &str| fm.iter().find(|(key, _)| key == k).map(|(_, v)| v);
    let headings = extract_headings(body);
    let title = [str_of(get("title")), str_of(get("name"))]
        .into_iter()
        .find(|s| !s.is_empty())
        .or_else(|| headings.first().cloned())
        .unwrap_or_default();
    let description = Some(str_of(get("description")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| str_of(get("summary")));
    let tags = list_of(get("tags").or_else(|| get("tag")))
        .iter()
        .map(|t| norm_tag(t))
        .filter(|t| !t.is_empty())
        .collect();
    let aliases = dedupe(
        list_of(get("aliases").or_else(|| get("alias")))
            .iter()
            .map(|s| js_trim(s).to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    );
    OkfDoc {
        title,
        kind: str_of(get("type")),
        description,
        tags,
        aliases,
        headings,
        body: body.to_string(),
        links: extract_links(body),
    }
}

/// `splitFrontmatter`.
pub fn split_frontmatter(raw: &str) -> (&str, &str) {
    match FRONTMATTER_RE.captures(raw) {
        Some(c) => (
            c.get(1).map_or("", |m| m.as_str()),
            &raw[c.get(0).expect("whole match").end()..],
        ),
        None => ("", raw.strip_prefix('\u{FEFF}').unwrap_or(raw)),
    }
}

/// `parseFrontmatter`: keys lowercased, in first-seen order, a later
/// duplicate overwriting the earlier value in place.
pub fn parse_frontmatter(src: &str) -> Vec<(String, Fm)> {
    let mut out: Vec<(String, Fm)> = vec![];
    if js_trim(src).is_empty() {
        return out;
    }
    let lines: Vec<&str> = LINE_SPLIT.split(src).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if js_trim(line).is_empty() || line.trim_start_matches(js_space).starts_with('#') {
            continue;
        }
        let Some(m) = KEY_RE.captures(line) else {
            continue;
        };
        let key = m[1].to_lowercase();
        let rest = js_trim(&m[2]);
        let value = if rest.is_empty() {
            let mut items = vec![];
            while i < lines.len() {
                let Some(lm) = ITEM_RE.captures(lines[i]) else {
                    break;
                };
                items.push(unquote(js_trim(&lm[1])).to_string());
                i += 1;
            }
            Fm::List(items)
        } else if rest.starts_with('[') && rest.ends_with(']') {
            Fm::List(
                rest[1..rest.len() - 1]
                    .split(',')
                    .map(|s| unquote(js_trim(s)).to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            )
        } else {
            Fm::Str(unquote(rest).to_string())
        };
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

/// `extractHeadings`.
fn extract_headings(body: &str) -> Vec<String> {
    let mut out = vec![];
    let lines: Vec<&str> = LINE_SPLIT.split(body).collect();
    for (i, line) in lines.iter().enumerate() {
        if let Some(c) = ATX_RE.captures(line) {
            out.push(js_trim(&c[1]).to_string());
            continue;
        }
        let next = lines.get(i + 1).copied().unwrap_or("");
        if !js_trim(line).is_empty() && SETEXT_RE.is_match(next) && !line.starts_with('-') {
            out.push(js_trim(line).to_string());
        }
    }
    out
}

/// `extractLinks`: wikilinks first, then markdown links, deduped per kind on
/// the lowercased target; external URLs and in-page anchors skipped.
pub fn extract_links(body: &str) -> Vec<OkfLink> {
    let mut out = vec![];
    let mut seen = HashSet::new();
    for c in WIKI_RE.captures_iter(body) {
        let target = js_trim(&c[1]);
        if target.is_empty() {
            continue;
        }
        if !seen.insert(format!("wiki:{}", target.to_lowercase())) {
            continue;
        }
        out.push(OkfLink {
            target: target.to_string(),
            wiki: true,
        });
    }
    for c in MD_RE.captures_iter(body) {
        let target = js_trim(&c[1]);
        let target = TITLE_TAIL_RE.replace(target, "");
        let target = js_trim(target.split('#').next().unwrap_or(""));
        if target.is_empty() || EXTERNAL_RE.is_match(target) {
            continue;
        }
        if !seen.insert(format!("md:{}", target.to_lowercase())) {
            continue;
        }
        out.push(OkfLink {
            target: target.to_string(),
            wiki: false,
        });
    }
    out
}

/// `str`.
fn str_of(v: Option<&Fm>) -> String {
    match v {
        Some(Fm::List(l)) => l.join(" "),
        Some(Fm::Str(s)) => js_trim(s).to_string(),
        None => String::new(),
    }
}

/// `list`.
fn list_of(v: Option<&Fm>) -> Vec<String> {
    match v {
        None => vec![],
        Some(Fm::List(l)) => l.clone(),
        Some(Fm::Str(s)) => s
            .split(',')
            .map(|x| js_trim(x).to_string())
            .filter(|x| !x.is_empty())
            .collect(),
    }
}

/// `normTag`.
fn norm_tag(t: &str) -> String {
    let t = js_trim(t);
    t.strip_prefix('#').unwrap_or(t).to_lowercase()
}

/// `dedupe`: case-insensitive, first spelling kept.
fn dedupe(xs: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    xs.into_iter()
        .filter(|x| seen.insert(x.to_lowercase()))
        .collect()
}

/// `unquote`.
fn unquote(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return &s[1..s.len() - 1];
    }
    s
}

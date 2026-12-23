//! `JSON.stringify({ persona, query, results }, null, 2)`, byte for byte:
//! JS number formatting, keys in the order the TypeScript objects have them,
//! `undefined` fields left out.

use super::api::JournalEntry;
use super::journal_ingest::JournalIngestResult;
use super::journal_render::JournalRenderResult;
use super::search::{Hit, Snip};

/// `String(n)` for a finite double: shortest round-trip digits, decimal
/// between 1e-6 and 1e21, exponent (`1e-7`, `1.5e+21`) outside, `-0` as `0`.
pub fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return "null".into();
    }
    let a = n.abs();
    if (1e-6..1e21).contains(&a) {
        return format!("{n}");
    }
    let e = format!("{n:e}");
    match e.split_once('e') {
        Some((m, exp)) if !exp.starts_with('-') => format!("{m}e+{exp}"),
        _ => e,
    }
}

fn string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn snip(s: &Snip) -> String {
    let mut out = string(&s.text);
    if let Some(u) = s.lone_high {
        out.pop();
        out.push_str(&format!("\\u{u:04x}\""));
    }
    out
}

fn hit(h: &Hit, pad: &str) -> String {
    let mut fields: Vec<(&str, String)> =
        vec![("path", string(&h.path)), ("scope", string(&h.scope))];
    let num = |v: Option<f64>| v.map(js_number);
    for (k, v) in [
        ("ftsScore", num(h.fts_score)),
        ("vecScore", num(h.vec_score)),
        ("rrfScore", num(h.rrf_score)),
        ("decayFactor", num(h.decay_factor)),
        ("source", h.source.as_deref().map(string)),
        ("audience", h.audience.as_deref().map(string)),
        ("origin", h.origin.as_deref().map(string)),
    ] {
        if let Some(v) = v {
            fields.push((k, v));
        }
    }
    fields.push(("snippet", snip(&h.snippet)));
    if h.expanded {
        fields.push(("expanded", "true".into()));
    }
    let inner = format!("{pad}  ");
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{inner}\"{k}\": {v}"))
        .collect();
    format!("{{\n{}\n{pad}}}", body.join(",\n"))
}

pub fn output(persona: &str, query: &str, hits: &[Hit]) -> String {
    let results = if hits.is_empty() {
        "[]".to_string()
    } else {
        let items: Vec<String> = hits
            .iter()
            .map(|h| format!("    {}", hit(h, "    ")))
            .collect();
        format!("[\n{}\n  ]", items.join(",\n"))
    };
    format!(
        "{{\n  \"persona\": {},\n  \"query\": {},\n  \"results\": {results}\n}}\n",
        string(persona),
        string(query)
    )
}

/// `JSON.stringify(items, null, 2)` for a string array at `pad` indentation.
/// An empty array is `[]` on the same line, as JavaScript prints it.
fn string_array(items: &[String], pad: &str) -> String {
    if items.is_empty() {
        return "[]".into();
    }
    let inner = format!("{pad}  ");
    let body: Vec<String> = items
        .iter()
        .map(|s| format!("{inner}{}", string(s)))
        .collect();
    format!("[\n{}\n{pad}]", body.join(",\n"))
}

/// One `JournalEntry`, keys in the order the TypeScript object has them
/// (`createdAt` a `Date`, so an ISO string; `conversation` omitted when
/// undefined).
fn journal_entry(e: &JournalEntry, pad: &str) -> String {
    let inner = format!("{pad}  ");
    let mut fields: Vec<(&str, String)> = vec![
        ("id", string(&e.id)),
        ("persona", string(&e.persona)),
        ("date", string(&e.date)),
        ("content", string(&e.content)),
        ("tags", string_array(&e.tags, &inner)),
        ("source", string(e.source.as_str())),
    ];
    if let Some(c) = &e.conversation {
        fields.push(("conversation", string(c)));
    }
    fields.push((
        "createdAt",
        string(&crate::js::iso(crate::js::ms_of(e.created_at))),
    ));
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{inner}\"{k}\": {v}"))
        .collect();
    format!("{{\n{}\n{pad}}}", body.join(",\n"))
}

/// `memory journal --json`: the day's rows as an array, two-space indented.
pub fn journal_entries(entries: &[JournalEntry]) -> String {
    if entries.is_empty() {
        return "[]".into();
    }
    let items: Vec<String> = entries
        .iter()
        .map(|e| format!("  {}", journal_entry(e, "  ")))
        .collect();
    format!("[\n{}\n]", items.join(",\n"))
}

/// `absorbDay`'s `JournalIngestResult`, or `null` when there was no file.
pub fn journal_ingest(r: Option<&JournalIngestResult>) -> String {
    let Some(r) = r else {
        return "null".into();
    };
    format!(
        "{{\n  \"date\": {},\n  \"parsed\": {},\n  \"inserted\": {},\n  \"merged\": {}\n}}",
        string(&r.date),
        r.parsed,
        r.inserted,
        r.merged
    )
}

/// `renderClosedDays`'s `JournalRenderResult`.
pub fn journal_render(r: &JournalRenderResult) -> String {
    format!(
        "{{\n  \"rendered\": {},\n  \"failed\": {},\n  \"pruned\": {},\n  \"backlogDays\": {}\n}}",
        string_array(&r.rendered, "  "),
        string_array(&r.failed, "  "),
        string_array(&r.pruned, "  "),
        r.backlog_days
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_as_js_does() {
        for (n, s) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (-1.5e-7, "-1.5e-7"),
            (1e21, "1e+21"),
            (123456789012345680000.0, "123456789012345680000"),
            (1.0 / 61.0, "0.01639344262295082"),
            (0.032266458495966696, "0.032266458495966696"),
        ] {
            assert_eq!(js_number(n), s, "{n}");
        }
    }

    #[test]
    fn journal_entries_are_json_stringify_with_two_spaces() {
        use crate::memory::api::{JournalEntry, JournalSource};
        use crate::memory::journal_ingest::JournalIngestResult;
        use crate::memory::journal_render::JournalRenderResult;
        assert_eq!(journal_entries(&[]), "[]");
        let at = crate::memory::store::time_of("2026-12-01T00:00:00.000Z");
        let e = JournalEntry {
            id: "abc".into(),
            persona: "p".into(),
            date: "2026-12-01".into(),
            content: "hi \"there\"".into(),
            tags: vec!["decision".into(), "lesson".into()],
            source: JournalSource::SelfWritten,
            conversation: Some("tick:1".into()),
            created_at: at,
        };
        let bare = JournalEntry {
            tags: vec![],
            conversation: None,
            ..e.clone()
        };
        assert_eq!(
            journal_entries(&[e]),
            "[\n  {\n    \"id\": \"abc\",\n    \"persona\": \"p\",\n    \"date\": \"2026-12-01\",\n    \"content\": \"hi \\\"there\\\"\",\n    \"tags\": [\n      \"decision\",\n      \"lesson\"\n    ],\n    \"source\": \"self\",\n    \"conversation\": \"tick:1\",\n    \"createdAt\": \"2026-12-01T00:00:00.000Z\"\n  }\n]"
        );
        // Empty tags stay `[]` on the line; an absent conversation is omitted.
        assert_eq!(
            journal_entries(&[bare]),
            "[\n  {\n    \"id\": \"abc\",\n    \"persona\": \"p\",\n    \"date\": \"2026-12-01\",\n    \"content\": \"hi \\\"there\\\"\",\n    \"tags\": [],\n    \"source\": \"self\",\n    \"createdAt\": \"2026-12-01T00:00:00.000Z\"\n  }\n]"
        );
        assert_eq!(journal_ingest(None), "null");
        assert_eq!(
            journal_ingest(Some(&JournalIngestResult {
                date: "2026-12-01".into(),
                parsed: 3,
                inserted: 2,
                merged: 1,
            })),
            "{\n  \"date\": \"2026-12-01\",\n  \"parsed\": 3,\n  \"inserted\": 2,\n  \"merged\": 1\n}"
        );
        assert_eq!(
            journal_render(&JournalRenderResult {
                rendered: vec!["2026-12-01".into()],
                failed: vec![],
                pruned: vec![],
                backlog_days: 0,
            }),
            "{\n  \"rendered\": [\n    \"2026-12-01\"\n  ],\n  \"failed\": [],\n  \"pruned\": [],\n  \"backlogDays\": 0\n}"
        );
    }

    #[test]
    fn output_is_json_stringify_with_two_spaces() {
        assert_eq!(
            output("p", "q", &[]),
            "{\n  \"persona\": \"p\",\n  \"query\": \"q\",\n  \"results\": []\n}\n"
        );
        let h = Hit {
            path: "kb/a.md".into(),
            scope: "kb".into(),
            snippet: Snip {
                text: "x\"y".into(),
                lone_high: Some(0xd83d),
            },
            expanded: true,
            ..Hit::default()
        };
        assert_eq!(
            output("p", "q", &[h]),
            "{\n  \"persona\": \"p\",\n  \"query\": \"q\",\n  \"results\": [\n    {\n      \"path\": \"kb/a.md\",\n      \"scope\": \"kb\",\n      \"snippet\": \"x\\\"y\\ud83d\",\n      \"expanded\": true\n    }\n  ]\n}\n"
        );
    }
}

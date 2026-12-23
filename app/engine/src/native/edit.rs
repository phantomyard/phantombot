//! Exact-text replacement for the `edit` tool (pi `core/tools/edit-diff.ts`).
//!
//! Every edit is matched against the same LF-normalized original. When one of
//! them only matches after normalizing (smart quotes, dashes, odd spaces,
//! trailing white space) the touched lines are rewritten from the normalized
//! text and every other line keeps its bytes.

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// Byte range in the LF-normalized original, and its new text.
struct Replacement {
    start: usize,
    end: usize,
    text: String,
}

fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// `normalizeForFuzzyMatch`.
fn fuzzy(s: &str) -> String {
    let nfkc = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc().normalize(s);
    let lines: Vec<&str> = nfkc
        .split('\n')
        .map(|l| l.trim_end_matches(crate::js::is_space))
        .collect();
    lines
        .join("\n")
        .chars()
        .map(|c| match c {
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

/// `fuzzyFindText`: (start, end, matched only after normalizing).
fn find(content: &str, old: &str) -> Option<(usize, usize, bool)> {
    if let Some(i) = content.find(old) {
        return Some((i, i + old.len(), false));
    }
    let old = fuzzy(old);
    let i = fuzzy(content).find(&old)?;
    Some((i, i + old.len(), true))
}

/// `countOccurrences`, counted on normalized text.
fn occurrences(content: &str, old: &str) -> usize {
    let (content, old) = (fuzzy(content), fuzzy(old));
    if old.is_empty() {
        // JavaScript's `split("")` cuts between UTF-16 units.
        return content.encode_utf16().count().saturating_sub(1);
    }
    content.matches(old.as_str()).count()
}

/// Start and end of every line, its newline included.
fn line_spans(s: &str) -> Vec<(usize, usize)> {
    let mut at = 0;
    s.split_inclusive('\n')
        .map(|l| {
            let span = (at, at + l.len());
            at = span.1;
            span
        })
        .collect()
}

fn splice(content: &str, reps: &[Replacement], offset: usize) -> String {
    let mut out = String::with_capacity(content.len());
    let mut at = 0;
    for r in reps {
        out.push_str(&content[at..r.start - offset]);
        out.push_str(&r.text);
        at = r.end - offset;
    }
    out.push_str(&content[at..]);
    out
}

/// `widenReplacementsToLines`: ranges matched in `base` (the normalized view)
/// as whole-line replacements of `original`.
fn widen_to_lines(
    original: &str,
    base: &str,
    reps: Vec<Replacement>,
) -> Result<Vec<Replacement>, String> {
    let from = line_spans(original);
    let lines = line_spans(base);
    if from.len() != lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .into(),
        );
    }
    const OUTSIDE: &str = "Replacement range is outside the base content.";
    let mut groups: Vec<(usize, usize, Vec<Replacement>)> = Vec::new();
    for r in reps {
        let first = lines
            .iter()
            .position(|&(s, e)| r.start >= s && r.start < e)
            .ok_or(OUTSIDE)?;
        let last = (first..lines.len())
            .find(|&i| lines[i].1 >= r.end)
            .ok_or(OUTSIDE)?;
        match groups.last_mut() {
            Some(g) if first <= g.1 => {
                g.1 = g.1.max(last);
                g.2.push(r);
            }
            _ => groups.push((first, last, vec![r])),
        }
    }
    Ok(groups
        .into_iter()
        .map(|(first, last, reps)| {
            let (start, end) = (lines[first].0, lines[last].1);
            Replacement {
                start: from[first].0,
                end: from[last].1,
                text: splice(&base[start..end], &reps, start),
            }
        })
        .collect())
}

/// `applyReplacementsToOriginal`: splice into the text with its own line
/// endings; new line breaks take the ending of the line they start on.
fn splice_original(original: &str, reps: &[Replacement]) -> String {
    // Only CRLF changes length when normalized.
    let crlf: Vec<usize> = original.match_indices("\r\n").map(|(i, _)| i).collect();
    let to_original = |offset: usize| {
        // The n-th CRLF at p has its LF at p - n in the normalized text.
        let before = crlf
            .iter()
            .enumerate()
            .take_while(|(n, p)| **p - n < offset)
            .count();
        offset + before
    };
    let mut out = String::with_capacity(original.len());
    let push = |out: &mut String, part: &str| {
        // A CR kept before a new LF would merge into one line break.
        if out.ends_with('\r') && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
    };
    let mut at = 0;
    for r in reps {
        let start = to_original(r.start);
        push(&mut out, &original[at..start]);
        push(
            &mut out,
            &r.text.replace('\n', line_ending_at(original, start)),
        );
        at = to_original(r.end);
    }
    push(&mut out, &original[at..]);
    out
}

fn line_ending_at(s: &str, offset: usize) -> &'static str {
    let bytes = s.as_bytes();
    let lf = bytes[offset..]
        .iter()
        .position(|b| *b == b'\n')
        .map(|i| i + offset)
        .or_else(|| bytes[..offset].iter().rposition(|b| *b == b'\n'));
    match lf {
        None if bytes.contains(&b'\r') => "\r",
        Some(i) if i > 0 && bytes[i - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// Apply `edits` to a file's text (its BOM kept). Errors are pi's own wording:
/// the model reads them and corrects itself.
pub fn apply(raw: &str, edits: &[Edit], path: &str) -> Result<String, String> {
    let (bom, original) = match raw.strip_prefix('\u{FEFF}') {
        Some(rest) => ("\u{FEFF}", rest),
        None => ("", raw),
    };
    let content = to_lf(original);
    let one = edits.len() == 1;
    let edits: Vec<Edit> = edits
        .iter()
        .map(|e| Edit {
            old_text: to_lf(&e.old_text),
            new_text: to_lf(&e.new_text),
        })
        .collect();
    if let Some(i) = edits.iter().position(|e| e.old_text.is_empty()) {
        return Err(if one {
            format!("oldText must not be empty in {path}.")
        } else {
            format!("edits[{i}].oldText must not be empty in {path}.")
        });
    }
    let any_fuzzy = edits
        .iter()
        .any(|e| find(&content, &e.old_text).is_some_and(|m| m.2));
    let base = if any_fuzzy {
        fuzzy(&content)
    } else {
        content.clone()
    };

    let mut matched: Vec<(usize, Replacement)> = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        let Some((start, end, _)) = find(&base, &e.old_text) else {
            return Err(if one {
                format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
            } else {
                format!("Could not find edits[{i}] in {path}. The oldText must match exactly including all whitespace and newlines.")
            });
        };
        let n = occurrences(&base, &e.old_text);
        if n > 1 {
            return Err(if one {
                format!("Found {n} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique.")
            } else {
                format!("Found {n} occurrences of edits[{i}] in {path}. Each oldText must be unique. Please provide more context to make it unique.")
            });
        }
        let text = e.new_text.clone();
        matched.push((i, Replacement { start, end, text }));
    }
    matched.sort_by_key(|(_, r)| r.start);
    if let Some(w) = matched.windows(2).find(|w| w[0].1.end > w[1].1.start) {
        return Err(format!(
            "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
            w[0].0, w[1].0
        ));
    }
    let mut reps: Vec<Replacement> = matched.into_iter().map(|(_, r)| r).collect();
    if any_fuzzy {
        reps = widen_to_lines(&content, &base, reps)?;
    }
    if splice(&content, &reps, 0) == content {
        return Err(if one {
            format!("No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected.")
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }
    Ok(format!("{bom}{}", splice_original(original, &reps)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(raw: &str, edits: &[(&str, &str)]) -> Result<String, String> {
        let edits: Vec<Edit> = edits
            .iter()
            .map(|(o, n)| Edit {
                old_text: o.to_string(),
                new_text: n.to_string(),
            })
            .collect();
        apply(raw, &edits, "f")
    }

    #[test]
    fn edits_all_match_the_original_text() {
        assert_eq!(run("a b c", &[("c", "a"), ("a", "c")]).unwrap(), "c b a");
    }

    #[test]
    fn untouched_lines_keep_their_line_endings_and_bom() {
        let got = run("\u{FEFF}one\r\ntwo\nthree\r\n", &[("one", "1\n1")]).unwrap();
        assert_eq!(got, "\u{FEFF}1\r\n1\r\ntwo\nthree\r\n");
    }

    #[test]
    fn a_fuzzy_match_rewrites_only_the_lines_it_touches() {
        let got = run(
            "say \u{201C}hi\u{201D}\nkeep \u{2014} me\n",
            &[("\"hi\"", "yo")],
        )
        .unwrap();
        assert_eq!(got, "say yo\nkeep \u{2014} me\n");
    }

    #[test]
    fn refusals_tell_the_model_what_to_fix() {
        let err = |raw, edits: &[(&str, &str)]| run(raw, edits).unwrap_err();
        assert!(err("a", &[("z", "y")]).starts_with("Could not find the exact text in f."));
        assert!(err("a a", &[("a", "y")]).starts_with("Found 2 occurrences of the text"));
        assert!(err("a", &[("", "y")]).contains("must not be empty"));
        assert!(err("a", &[("a", "a")]).starts_with("No changes made to f."));
        assert!(err("abc", &[("ab", "1"), ("bc", "2")]).contains("edits[0] and edits[1] overlap"));
        assert!(err("abc", &[("ab", "1"), ("z", "2")]).starts_with("Could not find edits[1]"));
    }
}

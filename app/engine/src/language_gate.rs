//! `lib/languageGate.ts` (#580): the deterministic language gate for pre-tool
//! narration.
//!
//! Answers one question — "is this short line confidently in a DIFFERENT
//! language from that one?" — not "what language is this?". Precision-first:
//! every ambiguous case returns `None`, which the caller treats as "leave it
//! alone". It never gates a reply body.
//!
//! Two stages, cheapest first:
//!
//!   1. SCRIPT. Non-Latin scripts (Cyrillic, Han, Kana, Hangul, Arabic,
//!      Hebrew, Greek, Devanagari, Thai) are decided by codepoint alone.
//!   2. LATIN FUNCTION WORDS. Within the Latin script, Western European
//!      languages are scored using words EXCLUSIVE to one profile. Shared
//!      words ("de", "la", "in") are ignored entirely rather than guessed at.
//!
//! The profiles are only as precise as their overlap is complete: a word
//! shared with another profiled language must be listed in EVERY profile that
//! owns it so the profiles cancel each other out. Duplicates within one list
//! count the same way (a word listed twice is never exclusive), matching the
//! TypeScript `owners.has(word) ? null : code` rule.

use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Minimum alphabetic tokens before we are willing to guess at all.
const MIN_TOKENS: usize = 3;
/// Minimum exclusive-marker hits for a Latin-script verdict.
const MIN_EXCLUSIVE_HITS: usize = 2;
/// The winner must hold this share of all exclusive hits.
const MIN_WINNER_SHARE: f64 = 0.75;
/// Share of letters one non-Latin script must hold to decide by script alone.
const MIN_SCRIPT_SHARE: f64 = 0.6;
/// Prose words of the user's message that decide the EXPECTED language.
const EXPECTED_HEAD_WORDS: usize = 40;

/// Function words per language (see the module docs on overlap).
const PROFILES: &[(&str, &[&str])] = &[
    (
        "en",
        &[
            "the", "and", "you", "your", "yours", "for", "with", "this", "that", "these", "those",
            "from", "into", "have", "has", "had", "will", "would", "should", "could", "are", "was",
            "were", "been", "being", "let", "just", "then", "about", "what", "which", "where",
            "when", "who", "why", "how", "there", "their", "they", "them", "we", "our", "us",
            "its", "of", "to", "or", "not", "but", "if", "so", "any", "all", "each", "every",
            "both", "same", "such", "more", "most", "other", "over", "after", "before", "still",
            "already", "again", "yet", "much", "many", "than", "while", "because", "though",
            "between", "does", "did", "doing", "make", "made", "get", "got", "need", "want",
            "know", "think", "like", "check", "checking", "looking", "reading", "pulling",
            "running", "grabbing", "fetching", "opening", "asking", "sec", "second", "first",
            "next", "here", "now", "one", "two", "am", "it", "on", "at", "as", "by", "be", "up",
            "out", "can", "my", "a", "in", "is", "no", "me", "do", "i", "an", "war", "die", "man",
        ],
    ),
    (
        "es",
        &[
            "el",
            "los",
            "las",
            "unos",
            "unas",
            "del",
            "al",
            "esto",
            "eso",
            "esta",
            "estos",
            "estas",
            "que",
            "qué",
            "porque",
            "pero",
            "para",
            "con",
            "sin",
            "sobre",
            "está",
            "están",
            "estoy",
            "estamos",
            "es",
            "son",
            "ser",
            "hay",
            "muy",
            "ya",
            "ahora",
            "luego",
            "aquí",
            "ahí",
            "allí",
            "también",
            "tambien",
            "voy",
            "vamos",
            "miro",
            "mirando",
            "busco",
            "buscando",
            "reviso",
            "revisando",
            "saco",
            "sacando",
            "verifico",
            "comprobando",
            "déjame",
            "dejame",
            "dame",
            "momento",
            "según",
            "segun",
            "tengo",
            "tiene",
            "hacer",
            "hago",
            "puedo",
            "puede",
            "puedes",
            "quiero",
            "necesito",
            "parece",
            "vale",
            "listo",
            "hecho",
            "hoy",
            "mañana",
            "ayer",
            "sí",
            "nos",
            "les",
            "su",
            "sus",
            "son",
            "mis",
            "tus",
            "cuando",
            "cuándo",
            "donde",
            "dónde",
            "cómo",
            "cuál",
            "nada",
            "todo",
            "todos",
            "algo",
            "bien",
            "más",
            "menos",
            "entre",
            "desde",
            "hasta",
            "hacia",
            "durante",
            "antes",
            "después",
            "despues",
            "mientras",
            "aunque",
            "cada",
            "otro",
            "otra",
            "mismo",
            "código",
            "codigo",
            "archivo",
            "mensaje",
            "cuenta",
            "año",
            "años",
            "otra",
            "usted",
            "a",
            "de",
            "se",
            "no",
            "me",
            "te",
            "lo",
            "una",
            "la",
            "le",
            "e",
            "i",
            "mi",
            "tu",
            "como",
            "si",
            "por",
            "un",
            "en",
            "y",
            "o",
            "das",
            "dos",
            "esse",
        ],
    ),
    (
        "fr",
        &[
            "les",
            "des",
            "du",
            "aux",
            "ce",
            "cette",
            "ces",
            "cela",
            "qui",
            "pour",
            "avec",
            "sans",
            "sur",
            "dans",
            "mais",
            "donc",
            "est",
            "sont",
            "être",
            "etre",
            "avoir",
            "fait",
            "faire",
            "je",
            "vous",
            "nous",
            "cherche",
            "regarde",
            "vérifie",
            "verifie",
            "ouvre",
            "lis",
            "voici",
            "voilà",
            "voila",
            "maintenant",
            "ensuite",
            "aussi",
            "très",
            "tres",
            "déjà",
            "deja",
            "son",
            "instant",
            "fichier",
            "année",
            "annee",
            "quoi",
            "où",
            "comment",
            "pourquoi",
            "toujours",
            "encore",
            "chaque",
            "autre",
            "même",
            "tout",
            "tous",
            "rien",
            "bien",
            "plus",
            "moins",
            "entre",
            "depuis",
            "vers",
            "pendant",
            "avant",
            "après",
            "apres",
            "alors",
            "aussi",
            "quand",
            "parce",
            "a",
            "de",
            "se",
            "ne",
            "me",
            "te",
            "la",
            "le",
            "une",
            "en",
            "et",
            "au",
            "il",
            "on",
            "y",
            "ou",
            "si",
            "par",
            "un",
            "i",
            "e",
            "que",
        ],
    ),
    (
        "de",
        &[
            "der",
            "die",
            "das",
            "den",
            "dem",
            "des",
            "ein",
            "eine",
            "einen",
            "einem",
            "und",
            "oder",
            "aber",
            "nicht",
            "kein",
            "keine",
            "ist",
            "sind",
            "war",
            "waren",
            "sein",
            "haben",
            "hat",
            "wird",
            "werden",
            "ich",
            "wir",
            "sie",
            "schaue",
            "prüfe",
            "pruefe",
            "lese",
            "hole",
            "jetzt",
            "dann",
            "auch",
            "sehr",
            "schon",
            "noch",
            "hier",
            "dort",
            "datei",
            "nachricht",
            "für",
            "fuer",
            "mit",
            "ohne",
            "über",
            "ueber",
            "nach",
            "vor",
            "bei",
            "zum",
            "zur",
            "was",
            "wer",
            "wie",
            "wo",
            "warum",
            "immer",
            "jede",
            "jeder",
            "andere",
            "alles",
            "nichts",
            "mehr",
            "weniger",
            "zwischen",
            "seit",
            "während",
            "waehrend",
            "weil",
            "wenn",
            "in",
            "im",
            "an",
            "am",
            "zu",
            "so",
            "es",
            "da",
            "man",
            "de",
            "e",
            "i",
        ],
    ),
    (
        "nl",
        &[
            "het",
            "een",
            "van",
            "voor",
            "met",
            "zonder",
            "maar",
            "want",
            "dus",
            "niet",
            "geen",
            "dat",
            "deze",
            "dit",
            "die",
            "zijn",
            "waren",
            "heeft",
            "hebben",
            "wordt",
            "worden",
            "ik",
            "jij",
            "wij",
            "kijk",
            "even",
            "kijken",
            "haal",
            "lees",
            "controleer",
            "dan",
            "ook",
            "hier",
            "daar",
            "bestand",
            "bericht",
            "jaar",
            "alleen",
            "wat",
            "wie",
            "hoe",
            "waar",
            "waarom",
            "altijd",
            "nog",
            "elke",
            "andere",
            "alles",
            "niets",
            "meer",
            "minder",
            "tussen",
            "sinds",
            "tijdens",
            "omdat",
            "als",
            "naar",
            "over",
            "aan",
            "bij",
            "uit",
            "op",
            "zo",
            "nu",
            "toch",
            "wel",
            "in",
            "is",
            "we",
            "was",
            "je",
            "de",
            "te",
            "en",
            "of",
            "me",
            "er",
            "e",
            "i",
            "u",
            "a",
            "men",
            "door",
            "man",
        ],
    ),
    (
        "it",
        &[
            "gli",
            "della",
            "dello",
            "delle",
            "degli",
            "nel",
            "nella",
            "perché",
            "perche",
            "però",
            "pero",
            "sono",
            "sia",
            "essere",
            "avere",
            "faccio",
            "fare",
            "guardo",
            "controllo",
            "adesso",
            "poi",
            "anche",
            "molto",
            "già",
            "gia",
            "qui",
            "messaggio",
            "anno",
            "sto",
            "cosa",
            "chi",
            "come",
            "dove",
            "quando",
            "sempre",
            "ancora",
            "ogni",
            "altro",
            "tutto",
            "tutti",
            "niente",
            "bene",
            "meno",
            "fra",
            "durante",
            "prima",
            "dopo",
            "mentre",
            "quindi",
            "con",
            "senza",
            "sul",
            "nei",
            "alla",
            "allo",
            "agli",
            "dal",
            "dai",
            "a",
            "di",
            "de",
            "se",
            "no",
            "me",
            "te",
            "lo",
            "la",
            "le",
            "i",
            "e",
            "in",
            "il",
            "un",
            "una",
            "non",
            "che",
            "per",
            "da",
            "o",
            "si",
            "sua",
            "mi",
        ],
    ),
    (
        "pt",
        &[
            "não", "nao", "dos", "das", "pelo", "pela", "isso", "isto", "aquele", "então", "entao",
            "estou", "estão", "estao", "ter", "tenho", "faço", "faco", "faz", "olho", "vejo",
            "agora", "depois", "também", "tambem", "muito", "já", "ja", "arquivo", "mensagem",
            "ano", "você", "voce", "onde", "quando", "quem", "sempre", "ainda", "cada", "outro",
            "tudo", "todos", "nada", "bem", "mais", "menos", "entre", "desde", "até", "ate",
            "durante", "antes", "enquanto", "porque", "com", "sem", "sobre", "para", "eu", "a",
            "de", "se", "no", "me", "te", "o", "os", "as", "um", "uma", "e", "i", "do", "na", "em",
            "que", "por", "mas", "esse", "essa", "ser", "la",
        ],
    ),
];

/// `EXCLUSIVE`: word -> the single profile that owns it, or none when more
/// than one profile lists it (or one lists it twice).
fn exclusive() -> &'static HashMap<&'static str, &'static str> {
    static EXCLUSIVE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    EXCLUSIVE.get_or_init(|| {
        let mut owners: HashMap<&'static str, Option<&'static str>> = HashMap::new();
        for (code, words) in PROFILES {
            for word in *words {
                if owners.contains_key(word) {
                    owners.insert(word, None);
                } else {
                    owners.insert(word, Some(code));
                }
            }
        }
        owners
            .into_iter()
            .filter_map(|(word, owner)| owner.map(|c| (word, c)))
            .collect()
    })
}

/// The profile that exclusively owns `word`, or `None` when more than one
/// profile lists it (and it therefore never votes). Exported for the test
/// that pins the known-shared words.
pub fn language_marker_owner(word: &str) -> Option<&'static str> {
    exclusive().get(word.to_lowercase().as_str()).copied()
}

pub struct LanguageGuess {
    /// ISO-639-1 code for a profiled Latin language, or a 4-letter script tag.
    pub code: &'static str,
    /// Share of exclusive hits held by the winner (1.0 for a script verdict).
    pub confidence: f64,
}

/// JavaScript's `\s` (WhiteSpace + LineTerminator): it includes U+FEFF, which
/// Unicode White_Space excludes, and excludes U+0085, which Unicode includes.
/// Rust's `\s` follows Unicode, so every JS whitespace class is spelled out.
const JS_WS: &str = r"\t\n\x0B\x0C\r \u{00A0}\u{FEFF}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}";

fn js_whitespace(ch: char) -> bool {
    matches!(
        ch as u32,
        0x09..=0x0D
            | 0x20
            | 0xA0
            | 0xFEFF
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
    )
}

fn ascii_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// Apply a pattern written without `\b` the way JS's `\b` would wrap it: an
/// ASCII word boundary on both ends. Rust's `\b` is Unicode-aware, so edges
/// like `日历foo@bar.com` or `日历.json` diverge otherwise (JS's `\w` is ASCII).
fn replace_at_ascii_boundaries(text: &str, re: &Regex, anchored: &Regex) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(m) = re.find_at(text, pos) else {
            break;
        };
        let start = m.start();
        let before_word = text[..start]
            .chars()
            .next_back()
            .map(ascii_word)
            .unwrap_or(false);
        let first_word = text[start..]
            .chars()
            .next()
            .map(ascii_word)
            .unwrap_or(false);
        if before_word == first_word {
            // No `\b` at this start; like the JS engine, retry one char later.
            let next = start + text[start..].chars().next().map_or(1, |c| c.len_utf8());
            out.push_str(&text[pos..next]);
            pos = next;
            continue;
        }
        // JS backtracks the match when the closing `\b` fails (e.g. a trailing
        // `.` or `-` it can drop to end on a word char). Take the longest
        // prefix that still matches the pattern and ends on a boundary.
        let mut end = m.end();
        let mut accepted = None;
        while end > start {
            let last_word = text[start..end]
                .chars()
                .next_back()
                .map(ascii_word)
                .unwrap_or(false);
            let after_word = text[end..].chars().next().map(ascii_word).unwrap_or(false);
            if last_word != after_word && anchored.is_match(&text[start..end]) {
                accepted = Some(end);
                break;
            }
            let Some(prev) = text[start..end].chars().next_back() else {
                break;
            };
            end -= prev.len_utf8();
        }
        let Some(end) = accepted else {
            let next = start + text[start..].chars().next().map_or(1, |c| c.len_utf8());
            out.push_str(&text[pos..next]);
            pos = next;
            continue;
        };
        out.push_str(&text[pos..start]);
        out.push(' ');
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Strip everything that carries no language: code, URLs, paths, identifiers,
/// digits, emoji. Narration is short, so a single stray `~/src/lib/foo.ts` is
/// enough to swamp six real words if we leave it in.
fn strip_non_prose(text: &str) -> String {
    static PLAIN: OnceLock<Vec<Regex>> = OnceLock::new();
    let plain = PLAIN.get_or_init(|| {
        vec![
            Regex::new(r"(?s)```.*?```").unwrap(),
            Regex::new(r"`[^`]*`").unwrap(),
            Regex::new(&format!(r"(?i)https?://[^{JS_WS}]+")).unwrap(),
        ]
    });
    let mut out = text.to_string();
    for re in plain {
        out = re.replace_all(&out, " ").into_owned();
    }
    static EMAIL: OnceLock<(Regex, Regex)> = OnceLock::new();
    let email = EMAIL.get_or_init(|| {
        let pat = r"[A-Za-z0-9_.+-]+@[A-Za-z0-9_-]+\.[A-Za-z0-9_.]+";
        (
            Regex::new(pat).unwrap(),
            Regex::new(&format!("^(?:{pat})$")).unwrap(),
        )
    });
    out = replace_at_ascii_boundaries(&out, &email.0, &email.1);
    static PATHS: OnceLock<Regex> = OnceLock::new();
    let paths =
        PATHS.get_or_init(|| Regex::new(r"[~./]?(?:[A-Za-z0-9_-]+/)+[A-Za-z0-9_.-]*").unwrap());
    out = paths.replace_all(&out, " ").into_owned();
    static DOTTED: OnceLock<(Regex, Regex)> = OnceLock::new();
    let dotted = DOTTED.get_or_init(|| {
        let pat = r"[\p{L}0-9_-]+(?:\.[\p{L}0-9_-]+)+";
        (
            Regex::new(pat).unwrap(),
            Regex::new(&format!("^(?:{pat})$")).unwrap(),
        )
    });
    out = replace_at_ascii_boundaries(&out, &dotted.0, &dotted.1);
    static TAIL: OnceLock<(Regex, Regex)> = OnceLock::new();
    let tail = TAIL.get_or_init(|| {
        (
            Regex::new(r"[#@][A-Za-z0-9_-]+").unwrap(),
            Regex::new(r"[0-9]+").unwrap(),
        )
    });
    out = tail.0.replace_all(&out, " ").into_owned();
    out = tail.1.replace_all(&out, " ").into_owned();
    out
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{L}]+(?:['’][\p{L}]+)?").unwrap())
}

/// Tokenize text that has ALREADY been through `strip_non_prose`.
fn tokenize(prose: &str) -> Vec<String> {
    token_re()
        .find_iter(&prose.to_lowercase())
        .map(|m| m.as_str().replace('’', "'"))
        .collect()
}

fn is_latin(ch: char) -> bool {
    matches!(ch as u32, 0x41..=0x5A | 0x61..=0x7A | 0xC0..=0x24F)
}

/// The non-Latin script one codepoint belongs to, if any.
fn script_of(ch: char) -> Option<&'static str> {
    Some(match ch as u32 {
        0x0400..=0x052F => "cyrl",
        0x0370..=0x03FF | 0x1F00..=0x1FFF => "grek",
        0x4E00..=0x9FFF | 0x3400..=0x4DBF => "hani",
        0x3040..=0x30FF => "kana",
        0xAC00..=0xD7AF | 0x1100..=0x11FF => "hang",
        0x0600..=0x06FF | 0x0750..=0x077F => "arab",
        0x0590..=0x05FF => "hebr",
        0x0900..=0x097F => "deva",
        0x0E00..=0x0E7F => "thai",
        _ => return None,
    })
}

/// Best-effort language of `text`, or `None` when we are not confident —
/// the common case for short interstitials ("ok", "Checking..."). Never
/// panics.
pub fn detect_language(text: &str, head_words: Option<usize>) -> Option<LanguageGuess> {
    let mut prose = strip_non_prose(text);
    if let Some(n) = head_words {
        prose = prose
            .split(js_whitespace)
            .filter(|w| !w.is_empty())
            .take(n)
            .collect::<Vec<_>>()
            .join(" ");
    }

    let mut latin: usize = 0;
    let mut script_counts: Vec<(&'static str, usize)> = Vec::new();
    for ch in prose.chars() {
        if is_latin(ch) {
            latin += 1;
            continue;
        }
        if let Some(code) = script_of(ch) {
            match script_counts.iter_mut().find(|(c, _)| *c == code) {
                Some((_, count)) => *count += 1,
                None => script_counts.push((code, 1)),
            }
        }
    }
    let total_letters: usize = latin + script_counts.iter().map(|(_, n)| *n).sum::<usize>();
    if total_letters == 0 {
        return None;
    }

    for (code, count) in &script_counts {
        if (*count as f64) / (total_letters as f64) >= MIN_SCRIPT_SHARE {
            return Some(LanguageGuess {
                code,
                confidence: 1.0,
            });
        }
    }
    // A non-Latin script present but not dominant means a mixed line — a
    // Latin sentence quoting a Chinese name. Refuse rather than score the
    // remainder.
    if !script_counts.is_empty() {
        return None;
    }

    let tokens = tokenize(&prose);
    if tokens.len() < MIN_TOKENS {
        return None;
    }

    let excl = exclusive();
    let mut hits: Vec<(&'static str, usize)> = Vec::new();
    let mut total: usize = 0;
    for token in &tokens {
        let Some(owner) = excl.get(token.as_str()) else {
            continue;
        };
        match hits.iter_mut().find(|(c, _)| c == owner) {
            Some((_, count)) => *count += 1,
            None => hits.push((owner, 1)),
        }
        total += 1;
    }
    if total < MIN_EXCLUSIVE_HITS {
        return None;
    }

    let mut best: Option<&'static str> = None;
    let mut best_count: usize = 0;
    for (code, count) in &hits {
        if *count > best_count {
            best = Some(code);
            best_count = *count;
        }
    }
    let code = best?;
    let confidence = (best_count as f64) / (total as f64);
    if confidence < MIN_WINNER_SHARE {
        return None;
    }
    Some(LanguageGuess { code, confidence })
}

fn blank_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"\n[{JS_WS}]*\n")).unwrap())
}

/// The language a turn's narration must be in, read from the user's message.
///
/// Separate from `detect_language` so no caller can accidentally score the
/// expected side the same way it scores a candidate: this side is head-capped,
/// because it decides for the whole turn.
pub fn expected_language_of(user_message: &str) -> Option<LanguageGuess> {
    // The user's own words first: a question followed by a long paste in
    // another language must not let the quoted material outvote the question.
    let opening = blank_line_re().splitn(user_message, 2).next().unwrap_or("");
    if let Some(guess) = detect_language(opening, Some(EXPECTED_HEAD_WORDS)) {
        return Some(guess);
    }
    detect_language(user_message, Some(EXPECTED_HEAD_WORDS))
}

/// Should a narration line in `candidate` be withheld from a user who wrote
/// in `expected_source`?
///
/// TRUE only when BOTH sides are confidently identified and they differ.
/// Every other combination — either side unreadable, either side too short,
/// same language — returns false, i.e. send it.
pub fn should_withhold_narration(expected_source: &str, candidate: &str) -> bool {
    let Some(expected) = expected_language_of(expected_source) else {
        return false;
    };
    let Some(actual) = detect_language(candidate, None) else {
        return false;
    };
    expected.code != actual.code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real pre-tool narration leaks recovered from stored turns (issue #580),
    /// paired with the real English user message that preceded each.
    const REAL_LEAKS: &[(&str, &str)] = &[
        (
            "When do we compact or reconstruct history?",
            "Miro en el código de compactación.",
        ),
        (
            "So just to be clear, the current situation is that we use a new key on every message?",
            "Verifico qué se manda hoy.",
        ),
        (
            "Robbie, can you have a read of the energy contract note you made yesterday?",
            "Buscando la nota del contrato de energía.",
        ),
        (
            "Can you please remind me how the harness failover on phantombot works?",
            "Buscando en memoria el failover de harness.",
        ),
        (
            "Robbie, I am driving to Niort in France. I need a decent car park with EV charging.",
            "Cherche les parkings avec bornes de recharge au centre de Niort.",
        ),
    ];

    #[test]
    fn identifies_the_profiled_latin_languages_on_narration_length_input() {
        assert_eq!(
            detect_language("Checking your calendar for the next slot", None).map(|g| g.code),
            Some("en")
        );
        assert_eq!(
            detect_language("Buscando la nota del contrato de energía", None).map(|g| g.code),
            Some("es")
        );
        assert_eq!(
            detect_language("Je cherche les parkings avec une borne", None).map(|g| g.code),
            Some("fr")
        );
        assert_eq!(
            detect_language("Ik kijk even in het bestand voor jou", None).map(|g| g.code),
            Some("nl")
        );
        assert_eq!(
            detect_language("Ich schaue jetzt in die Datei für dich", None).map(|g| g.code),
            Some("de")
        );
    }

    #[test]
    fn decides_non_latin_scripts_by_codepoint_with_no_word_list() {
        assert_eq!(
            detect_language("Проверяю твой календарь", None).map(|g| g.code),
            Some("cyrl")
        );
        assert_eq!(
            detect_language("正在查看你的日历", None).map(|g| g.code),
            Some("hani")
        );
        assert_eq!(
            detect_language("カレンダーを確認しています", None).map(|g| g.code),
            Some("kana")
        );
        assert_eq!(
            detect_language("캘린더를 확인하고 있습니다", None).map(|g| g.code),
            Some("hang")
        );
        assert_eq!(
            detect_language("أتحقق من التقويم الخاص بك", None).map(|g| g.code),
            Some("arab")
        );
    }

    #[test]
    fn returns_none_rather_than_guessing_at_short_interstitials() {
        for s in ["ok", "Checking…", "Un momento", "Sec", "👍", ""] {
            assert!(
                detect_language(s, None).is_none(),
                "expected none for {s:?}"
            );
        }
    }

    #[test]
    fn returns_none_on_mixed_language_lines() {
        assert!(
            detect_language("Checking the file — un momento, déjame ver qué hay", None).is_none()
        );
        // Latin sentence quoting a non-Latin name.
        assert!(detect_language("Looking up the 日历 entry for you now", None).is_none());
    }

    #[test]
    fn code_paths_and_identifiers_do_not_vote() {
        assert_eq!(
            detect_language(
                "Checking src/lib/foo/bar.ts and ~/etc/una/del/las now",
                None
            )
            .map(|g| g.code),
            Some("en")
        );
        assert!(detect_language("`el la del los las`", None).is_none());
    }

    #[test]
    fn one_marker_among_proper_nouns_is_below_the_floor() {
        assert!(detect_language("Revisando Vesuvius Isio Amity", None).is_none());
    }

    #[test]
    fn a_split_vote_is_no_vote() {
        assert!(detect_language("Checking Isio, Vesuvius y Amity", None).is_none());
    }

    #[test]
    fn dotted_identifiers_do_not_vote() {
        // Regression: this line scored as Portuguese before hostnames were
        // stripped, because `nos.lol` contributed the token "nos".
        assert!(detect_language(
            "**Current (7):** nos.lol, relay.nostr.com, relay.primal.net, offchain.pub",
            None
        )
        .is_none());
    }

    #[test]
    fn words_shared_between_profiled_languages_never_become_a_marker() {
        let shared: &[(&str, &[&str])] = &[
            ("in", &["en", "nl", "de", "it"]),
            ("is", &["en", "nl"]),
            ("no", &["en", "es", "it", "pt"]),
            ("de", &["es", "fr", "nl", "pt", "it"]),
            ("se", &["es", "fr", "pt", "it"]),
            ("me", &["en", "es", "fr", "nl", "pt", "it"]),
            ("la", &["es", "fr", "it", "pt", "en"]),
            ("le", &["es", "fr", "it", "en"]),
            ("a", &["en", "es", "fr", "nl", "pt", "it"]),
            ("une", &["fr"]),
            ("war", &["en", "de"]),
            ("die", &["en", "de"]),
            ("son", &["es", "fr"]),
            ("que", &["es", "fr", "pt", "it"]),
            ("si", &["es", "fr", "it"]),
            ("por", &["es", "pt"]),
            ("man", &["de", "nl"]),
            ("was", &["en", "de", "nl"]),
            ("we", &["en", "nl"]),
            ("do", &["en", "pt"]),
            ("of", &["en", "nl"]),
            ("the", &["en"]),
            ("und", &["de"]),
            ("het", &["nl"]),
        ];
        for (word, owners) in shared {
            let exclusive = language_marker_owner(word);
            if owners.len() > 1 {
                assert_eq!(exclusive, None, "{word} must not be exclusive");
            } else {
                assert_eq!(exclusive, Some(owners[0]), "{word} owner");
            }
        }
    }

    #[test]
    fn withholds_every_real_observed_leak() {
        for (user_message, narration) in REAL_LEAKS {
            assert!(
                should_withhold_narration(user_message, narration),
                "leak not withheld: {narration:?}"
            );
        }
    }

    #[test]
    fn passes_narration_that_matches_the_users_language() {
        assert!(!should_withhold_narration(
            "Robbie, vamos a hablar español a partir de ahora por favor",
            "Buscando la nota del contrato de energía.",
        ));
        assert!(!should_withhold_narration(
            "Can you check the energy contract note for me?",
            "Checking that note for you now",
        ));
    }

    #[test]
    fn passes_when_either_side_is_unreadable_the_gate_never_guesses() {
        assert!(!should_withhold_narration(
            "ok",
            "Buscando la nota del contrato"
        ));
        assert!(!should_withhold_narration(
            "Can you check the energy note for me?",
            "Un momento"
        ));
        assert!(!should_withhold_narration(
            "~/src/lib/foo.ts",
            "Buscando la nota del contrato"
        ));
    }

    #[test]
    fn does_not_withhold_narration_about_foreign_content() {
        assert!(!should_withhold_narration(
            "Can you read the jaarnota from Vattenfall and tell me the total?",
            "Opening the jaarnota now and pulling the total for you",
        ));
    }

    const DUTCH_QUESTION_WITH_ENGLISH_PASTE: &str = "de build is kapot, wat betekent dit?\n\nError: the module could not be resolved because the import path does not\nexist in this workspace and the build step therefore could not continue\nwith the rest of the compilation for these files.";

    #[test]
    fn a_long_quoted_paste_does_not_outvote_the_question_it_is_attached_to() {
        // Scored whole, the English paste wins and Dutch narration gets eaten.
        assert_eq!(
            detect_language(DUTCH_QUESTION_WITH_ENGLISH_PASTE, None).map(|g| g.code),
            Some("en")
        );
        // Scored as the user's message, the Dutch question decides.
        assert_eq!(
            expected_language_of(DUTCH_QUESTION_WITH_ENGLISH_PASTE).map(|g| g.code),
            Some("nl")
        );
        assert!(!should_withhold_narration(
            DUTCH_QUESTION_WITH_ENGLISH_PASTE,
            "Ik kijk even in het bestand voor je"
        ));
    }

    #[test]
    fn falls_back_to_the_whole_message_when_the_opening_cannot_be_scored() {
        let greeting =
            "Hi Robbie,\n\nCan you check the energy contract note and tell me what the total is?";
        assert_eq!(expected_language_of(greeting).map(|g| g.code), Some("en"));
    }

    #[test]
    fn word_boundaries_stay_ascii_only_like_js_and_bom_is_whitespace() {
        // JS `\b` is ASCII (`\w` = [A-Za-z0-9_]), Rust's is Unicode: these
        // outputs match the TS module's stripNonProse byte for byte.
        assert_eq!(strip_non_prose("日历foo@bar.com"), "日历 ");
        assert_eq!(
            strip_non_prose("Checking the 日历.json file now"),
            "Checking the 日历.json file now"
        );
        assert_eq!(strip_non_prose("a@b.c. x"), " . x");
        assert_eq!(
            strip_non_prose("Checking foo-bar.baz- now"),
            "Checking  - now"
        );
        // JS `\s` includes U+FEFF and excludes U+0085.
        assert_eq!(strip_non_prose("https://a.b/c\u{FEFF}não"), " \u{FEFF}não");
        assert_eq!(
            strip_non_prose("one\u{0085}two three four five"),
            "one\u{0085}two three four five"
        );
        assert!(detect_language("日历foo@bar.com", None).map(|g| g.code) == Some("hani"));
        assert!(detect_language("Checking the 日历.json file now", None).is_none());
        assert!(detect_language("https://a.b/c\u{FEFF}não", None).is_none());
        assert!(detect_language("déjà \u{FEFF}vu the", Some(5)).is_none());
        assert_eq!(
            detect_language("one\u{0085}two three four five", Some(5)).map(|g| g.code),
            Some("en")
        );
    }

    #[test]
    fn still_catches_the_leak_when_there_is_no_paste_at_all() {
        assert!(should_withhold_narration(
            "Robbie, can you have a read of the energy contract note you made yesterday?",
            "Buscando la nota del contrato de energía."
        ));
    }
}

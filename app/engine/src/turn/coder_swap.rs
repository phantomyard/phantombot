//! Coding-brain auto-swap (src/lib/coderSwap.ts, R6 #861).
//!
//! A CRS-style weighted scorer that decides, per turn, whether the incoming
//! user message is a "probable coding job" and the Pi harness should swap its
//! PRIMARY model to the configured CODING model for that single turn. Also the
//! per-conversation `/coder` / `/nocoder` override store (sliding idle TTL).
//!
//! The decision is a pure function of the text (and recent USER turns): each
//! distinct signal contributes its weight ONCE. HARD signals (PR/MR URLs and
//! phrases) trip the threshold on their own; STRONG signals are 2; WEAK are 1.
//! With conversation history the current message is judged in context of the
//! recent decayed window (one gate + three lanes), so a follow-up inside a
//! coding job keeps the brain while pure chat flips straight back.
//!
//! The TS `word(...)` helper uses JS lookaround boundaries (`\p{L}\p{N}_`);
//! the `regex` crate has no lookaround, so the boundary is checked by hand and
//! alternatives are compiled longest-first (leftmost-first without backtracking
//! would otherwise stop at `commit` inside `commits`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::js;
use crate::paths;
use crate::turn::cooldown_persist::write_file_atomic;

/// The single paranoia-level dial: distinct-weight sum at/above which we swap.
pub const CODER_SWAP_THRESHOLD: i32 = 3;

/// How many times the Pi harness will attempt a turn on the SWAPPED coding
/// model before giving up on the swap and re-running the turn on the primary.
pub const CODER_SWAP_MAX_ATTEMPTS: u32 = 3;

/// Weight that, on its own, meets any reasonable threshold (HARD signals).
const HARD: i32 = 100;

/// Sliding idle TTL of a manual override (same 10-minute window as reply-mode).
pub const DEFAULT_CODER_SWAP_OVERRIDE_TTL_MS: f64 = 600_000.0;

enum Matcher {
    /// `word(...)`: alternation bounded by a Unicode word class on both sides.
    Word(Regex),
    /// Plain regex (no boundary; still case-insensitive + Unicode like `iu`).
    Plain(Regex),
    /// `code_path`: `src/` (left-bounded) or a path ending in a code-file
    /// extension (right-bounded).
    CodePath { src: Regex, file: Regex },
}

struct Signal {
    id: &'static str,
    weight: i32,
    matcher: Matcher,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `word(...alts)`: `(?<![\p{L}\p{N}_])(?:a|b)(?![\p{L}\p{N}_])`, flags `iu`.
/// Alternates are ordered longest-first because the engine has no backtracking
/// into a rejected boundary.
fn word(alts: &[&str]) -> Matcher {
    let mut sorted: Vec<&str> = alts.to_vec();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.chars().count()));
    let body = sorted
        .iter()
        .map(|a| regex::escape(a))
        .collect::<Vec<_>>()
        .join("|");
    Matcher::Word(Regex::new(&format!("(?i)(?:{body})")).expect("static word regex"))
}

fn plain(pattern: &str) -> Matcher {
    Matcher::Plain(Regex::new(pattern).expect("static regex"))
}

fn code_path() -> Matcher {
    Matcher::CodePath {
        src: Regex::new(r"(?i)src/").expect("static regex"),
        // Longest extension first (tsx before ts, yaml before yml, ...).
        file: Regex::new(
            r"(?i)[A-Za-z0-9_./-]+\.(?:tsx|jsx|cpp|hpp|json|yaml|yml|toml|java|sql|ts|js|py|go|rs|rb|cc|sh|c|h)",
        )
        .expect("static regex"),
    }
}

fn signals() -> &'static [Signal] {
    static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
    SIGNALS.get_or_init(|| {
        vec![
            // ── HARD: unambiguous PR/MR signals (trip on their own) ──
            Signal {
                id: "pr_mr_url",
                weight: HARD,
                matcher: plain(
                    r"(?i)/(?:pull|pull-requests|merge_requests)/[0-9]+|/-/merge_requests/[0-9]+",
                ),
            },
            Signal {
                id: "pull_merge_request_phrase",
                weight: HARD,
                matcher: word(&[
                    "pull request",
                    "pull-request",
                    "merge request",
                    "merge-request",
                ]),
            },
            Signal {
                id: "code_review_phrase",
                weight: HARD,
                matcher: word(&[
                    "code review",
                    "review this pr",
                    "review this mr",
                    "review the pr",
                    "review the mr",
                ]),
            },
            // ── STRONG (2) ──
            Signal {
                id: "refactor",
                weight: 2,
                matcher: word(&[
                    "refactor",
                    "refactors",
                    "refactoring",
                    "refactorizar",
                    "refactorización",
                ]),
            },
            Signal {
                id: "codebase",
                weight: 2,
                matcher: word(&[
                    "codebase",
                    "code base",
                    "repository",
                    "repositories",
                    "repositorio",
                    "repositorios",
                ]),
            },
            Signal {
                id: "repo",
                weight: 2,
                matcher: word(&["repo", "repos"]),
            },
            Signal {
                id: "forge",
                weight: 2,
                matcher: word(&["github", "gitlab", "bitbucket"]),
            },
            Signal {
                id: "diff",
                weight: 2,
                matcher: word(&["diff", "diffs", "merge conflict", "merge conflicts"]),
            },
            Signal {
                id: "pr_mr_token",
                weight: 2,
                matcher: word(&["pr", "mr"]),
            },
            Signal {
                id: "code_path",
                weight: 2,
                matcher: code_path(),
            },
            Signal {
                id: "review_merge_verb",
                weight: 2,
                matcher: word(&["revisar", "revisión", "fusionar", "nakijken", "samenvoegen"]),
            },
            // ── WEAK (1) ──
            Signal {
                id: "code",
                weight: 1,
                matcher: word(&["code", "coding", "código", "source code"]),
            },
            Signal {
                id: "source",
                weight: 1,
                matcher: word(&["src", "source", "fuente", "bron"]),
            },
            Signal {
                id: "git",
                weight: 1,
                matcher: word(&["git"]),
            },
            Signal {
                id: "vcs_verb",
                weight: 1,
                matcher: word(&[
                    "commit",
                    "commits",
                    "push",
                    "pushed",
                    "merge",
                    "merged",
                    "rebase",
                    "cherry-pick",
                ]),
            },
            Signal {
                id: "branch",
                weight: 1,
                matcher: word(&["branch", "branches", "rama", "ramas", "tak", "takken"]),
            },
            Signal {
                id: "review_en",
                weight: 1,
                matcher: word(&["review", "reviews", "reviewing"]),
            },
            Signal {
                id: "deploy_build",
                weight: 1,
                matcher: word(&[
                    "deploy",
                    "deployment",
                    "desplegar",
                    "build",
                    "builds",
                    "compile",
                    "compilar",
                ]),
            },
            Signal {
                id: "code_unit",
                weight: 1,
                matcher: word(&[
                    "function",
                    "functions",
                    "función",
                    "class",
                    "classes",
                    "module",
                    "modules",
                    "método",
                    "method",
                    "methods",
                ]),
            },
            Signal {
                id: "bugfix",
                weight: 1,
                matcher: word(&[
                    "bug", "bugs", "bugfix", "fix", "fixes", "patch", "patches", "hotfix",
                ]),
            },
            Signal {
                id: "ci",
                weight: 1,
                matcher: word(&[
                    "ci",
                    "cd",
                    "pipeline",
                    "pipelines",
                    "lint",
                    "linter",
                    "typecheck",
                    "unit test",
                    "unit tests",
                ]),
            },
        ]
    })
}

/// One occurrence of `re` whose match is not glued to a word character on
/// either side. Advances one character past a rejected match start so an
/// overlapping candidate is never skipped.
fn bounded_match(re: &Regex, text: &str) -> bool {
    let mut start = 0;
    while start < text.len() {
        let Some(m) = re.find_at(text, start) else {
            return false;
        };
        let before_ok = text[..m.start()]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = text[m.end()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        match text[m.start()..].chars().next() {
            Some(c) => start = m.start() + c.len_utf8(),
            None => return false,
        }
    }
    false
}

/// The `code_path` signal: `src/` not preceded by a word char, or a path-ish
/// token ending in a code-file extension not followed by a word char.
fn code_path_match(src: &Regex, file: &Regex, text: &str) -> bool {
    let mut start = 0;
    while start < text.len() {
        let Some(m) = src.find_at(text, start) else {
            break;
        };
        let before_ok = text[..m.start()]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        if before_ok {
            return true;
        }
        match text[m.start()..].chars().next() {
            Some(c) => start = m.start() + c.len_utf8(),
            None => break,
        }
    }
    let mut start = 0;
    while start < text.len() {
        let Some(m) = file.find_at(text, start) else {
            return false;
        };
        let after_ok = text[m.end()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if after_ok {
            return true;
        }
        match text[m.start()..].chars().next() {
            Some(c) => start = m.start() + c.len_utf8(),
            None => return false,
        }
    }
    false
}

impl Signal {
    fn matches(&self, text: &str) -> bool {
        match &self.matcher {
            Matcher::Word(re) => bounded_match(re, text),
            Matcher::Plain(re) => re.is_match(text),
            Matcher::CodePath { src, file } => code_path_match(src, file, text),
        }
    }
}

/// `CodingScore`: sum of distinct signal weights + the ids that matched.
#[derive(Debug, Clone, PartialEq)]
pub struct CodingScore {
    pub score: i32,
    pub hits: Vec<&'static str>,
}

/// One turn's coding intent, with the HARD lane split out from the soft weights.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnIntent {
    pub soft: i32,
    pub hard: bool,
    pub hits: Vec<&'static str>,
}

/// `analyzeTurn`: analyze a single piece of text, HARD lane separated from the
/// soft weights. Each distinct signal contributes once.
pub fn analyze_turn(text: &str) -> TurnIntent {
    if text.is_empty() {
        return TurnIntent {
            soft: 0,
            hard: false,
            hits: Vec::new(),
        };
    }
    let mut soft = 0;
    let mut hard = false;
    let mut hits = Vec::new();
    for sig in signals() {
        if sig.matches(text) {
            hits.push(sig.id);
            if sig.weight >= HARD {
                hard = true;
            } else {
                soft += sig.weight;
            }
        }
    }
    TurnIntent { soft, hard, hits }
}

/// `scoreCodingIntent`: the flat CRS sum; a HARD hit folds back in as `HARD`.
pub fn score_coding_intent(text: &str) -> CodingScore {
    let t = analyze_turn(text);
    CodingScore {
        score: t.soft + if t.hard { HARD } else { 0 },
        hits: t.hits,
    }
}

/// The context-window dials.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextConfig {
    pub decay: f64,
    pub window: usize,
    pub saturation: i32,
    pub ratio_threshold: f64,
    pub prior: f64,
    pub carry_floor: f64,
    pub hard_release_floor: f64,
}

/// Defaults: a lone coding message swaps at soft ≥ 3 (legacy parity); a soft
/// anchor carries through ~1 follow-up; a PR link carries ~3 follow-ups.
pub const CONTEXT_DEFAULTS: ContextConfig = ContextConfig {
    decay: 0.5,
    window: 6,
    saturation: 3,
    ratio_threshold: 0.3,
    prior: 2.0,
    carry_floor: 0.3,
    hard_release_floor: 0.1,
};

#[derive(Debug, Clone, PartialEq)]
pub struct PerTurn {
    pub age: usize,
    pub soft: i32,
    pub hard: bool,
    pub weight: f64,
    pub norm: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextScore {
    pub swap: bool,
    pub reason: String,
    pub eligible: bool,
    pub intensity: f64,
    pub ratio_threshold: f64,
    pub hard_carry: f64,
    pub anchor_carry: f64,
    pub per_turn: Vec<PerTurn>,
}

/// `scoreCodingContext`: `user_texts` is oldest→newest with the current
/// message LAST (assistant turns excluded by the caller).
pub fn score_coding_context(user_texts: &[String], cfg: &ContextConfig) -> ContextScore {
    // JS `slice(-0)` is `slice(0)`: window 0 keeps the whole list.
    let win = if cfg.window == 0 || cfg.window >= user_texts.len() {
        user_texts
    } else {
        &user_texts[user_texts.len() - cfg.window..]
    };
    let n = win.len();
    let mut coding_sum = 0.0f64;
    let mut total_weight = 0.0f64;
    let mut hard_carry = 0.0f64;
    let mut anchor_carry = 0.0f64;
    let mut current = TurnIntent {
        soft: 0,
        hard: false,
        hits: Vec::new(),
    };
    let mut per_turn = Vec::with_capacity(n);
    for (i, text) in win.iter().enumerate() {
        let age = n - 1 - i;
        let weight = cfg.decay.powi(age as i32);
        let t = analyze_turn(text);
        if age == 0 {
            current = t.clone();
        }
        let norm = if cfg.saturation > 0 {
            (t.soft as f64 / cfg.saturation as f64).min(1.0)
        } else {
            0.0
        };
        coding_sum += weight * norm;
        total_weight += weight;
        if t.hard {
            hard_carry = hard_carry.max(weight);
        }
        if t.hard || t.soft >= cfg.saturation {
            anchor_carry = anchor_carry.max(weight);
        }
        per_turn.push(PerTurn {
            age,
            soft: t.soft,
            hard: t.hard,
            weight,
            norm,
        });
    }
    let intensity = if total_weight > 0.0 {
        coding_sum / (total_weight + cfg.prior)
    } else {
        0.0
    };

    let eligible = current.soft > 0 || current.hard;
    let hard_swap = hard_carry >= cfg.hard_release_floor;
    let anchor_swap = anchor_carry >= cfg.carry_floor;
    let ratio_swap = intensity >= cfg.ratio_threshold;
    let swap = eligible && (hard_swap || anchor_swap || ratio_swap);

    let reason = if !eligible {
        "ineligible:current-not-code".to_string()
    } else if hard_swap {
        format!("hard-carry:{hard_carry:.2}>={}", cfg.hard_release_floor)
    } else if anchor_swap {
        format!("anchor-carry:{anchor_carry:.2}>={}", cfg.carry_floor)
    } else {
        format!(
            "intensity:{intensity:.2}{}{}",
            if ratio_swap { ">=" } else { "<" },
            cfg.ratio_threshold
        )
    };

    ContextScore {
        swap,
        reason,
        eligible,
        intensity,
        ratio_threshold: cfg.ratio_threshold,
        hard_carry,
        anchor_carry,
        per_turn,
    }
}

/// `CoderSwapMode`: a persisted manual override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoderSwapMode {
    On,
    Off,
}

impl CoderSwapMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// `CoderSwapRequest`: what `/coder` can ask for ("default" clears).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoderSwapRequest {
    On,
    Off,
    Default,
}

/// `normalizeCoderSwapRequest`: synonyms map to on/off/default; unknown → None.
pub fn normalize_coder_swap_request(value: &str) -> Option<CoderSwapRequest> {
    match value {
        "on" | "enable" | "enabled" | "force" => Some(CoderSwapRequest::On),
        "off" | "disable" | "disabled" | "no" => Some(CoderSwapRequest::Off),
        "default" | "clear" | "auto" | "" => Some(CoderSwapRequest::Default),
        _ => None,
    }
}

/// `SwapDecision`: which model to pin and why.
#[derive(Debug, Clone, PartialEq)]
pub struct SwapDecision {
    pub model: Option<String>,
    pub swapped: bool,
    pub reason: String,
    pub score: i32,
}

/// A prior turn as `resolveSwapModel` receives it.
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationTurn {
    pub role: TurnRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
}

/// The `resolveSwapModel` input. `history: None` selects the legacy flat
/// scorer; `Some` selects the context-window path.
pub struct ResolveSwapInput<'a> {
    pub text: &'a str,
    pub override_mode: Option<CoderSwapMode>,
    pub primary_model: Option<&'a str>,
    pub coding_model: Option<&'a str>,
    pub threshold: Option<i32>,
    pub history: Option<&'a [ConversationTurn]>,
    pub context: Option<ContextConfig>,
}

/// `resolveSwapModel`: override wins, else the scorer decides. With no coding
/// model — or a coding model equal to the primary — nothing swaps.
pub fn resolve_swap_model(input: &ResolveSwapInput<'_>) -> SwapDecision {
    let primary = input.primary_model.map(str::to_string);
    let coding_model = input.coding_model.filter(|s| !s.is_empty());
    if coding_model.is_none() || coding_model == input.primary_model {
        return SwapDecision {
            model: primary,
            swapped: false,
            reason: if coding_model.is_some() {
                "coder-equals-primary"
            } else {
                "no-coding-model"
            }
            .into(),
            score: 0,
        };
    }
    let coding = coding_model.map(str::to_string);
    match input.override_mode {
        Some(CoderSwapMode::Off) => {
            return SwapDecision {
                model: primary,
                swapped: false,
                reason: "override:off".into(),
                score: 0,
            }
        }
        Some(CoderSwapMode::On) => {
            return SwapDecision {
                model: coding,
                swapped: true,
                reason: "override:on".into(),
                score: 0,
            }
        }
        None => {}
    }

    let Some(history) = input.history else {
        // Legacy flat-sum path: no history available.
        let threshold = input.threshold.unwrap_or(CODER_SWAP_THRESHOLD);
        let score = score_coding_intent(input.text).score;
        let swapped = score >= threshold;
        return SwapDecision {
            model: if swapped { coding } else { primary },
            swapped,
            reason: format!("score:{score}/{threshold}"),
            score,
        };
    };

    // Context-window path: judge the current message alongside recent USER turns.
    let cfg = input.context.unwrap_or(CONTEXT_DEFAULTS);
    let mut user_texts: Vec<String> = history
        .iter()
        .filter(|t| t.role == TurnRole::User)
        .map(|t| t.text.clone())
        .collect();
    user_texts.push(input.text.to_string());
    let ctx = score_coding_context(&user_texts, &cfg);
    SwapDecision {
        model: if ctx.swap { coding } else { primary },
        swapped: ctx.swap,
        reason: ctx.reason,
        score: score_coding_intent(input.text).score,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Per-conversation manual override store
// ───────────────────────────────────────────────────────────────────────────

/// `coderSwapStatePath()`: `PHANTOMBOT_CODER_SWAP_STATE` wins when set (even
/// empty, like `??`), else `<xdgStateHome>/phantombot/coder-swap-overrides.json`.
pub fn coder_swap_state_path() -> PathBuf {
    coder_swap_state_path_for(std::env::var_os("PHANTOMBOT_CODER_SWAP_STATE").as_deref())
}

pub fn coder_swap_state_path_for(env: Option<&OsStr>) -> PathBuf {
    match env {
        Some(v) => PathBuf::from(v),
        None => paths::join(
            &paths::join(&paths::xdg_state_home(), "phantombot"),
            "coder-swap-overrides.json",
        ),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct StoredOverride {
    mode: String,
    touched_at: String,
}

fn key(persona: &str, conversation: &str) -> String {
    format!("{persona}\0{conversation}")
}

/// `load`: missing → empty; unreadable/invalid JSON → Err (the TS loader
/// rethrows anything but ENOENT); a non-object document → empty.
fn load(path: &Path) -> io::Result<BTreeMap<String, StoredOverride>> {
    let mut out = BTreeMap::new();
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let Value::Object(map) = parsed else {
        return Ok(out);
    };
    for (k, v) in map {
        let Value::Object(entry) = v else { continue };
        let mode = entry.get("mode").and_then(Value::as_str);
        let touched_at = entry.get("touchedAt").and_then(Value::as_str);
        if let (Some(mode), Some(touched_at)) = (mode, touched_at) {
            out.insert(
                k,
                StoredOverride {
                    mode: mode.to_string(),
                    touched_at: touched_at.to_string(),
                },
            );
        }
    }
    Ok(out)
}

/// `save`: `JSON.stringify(state, null, 2) + "\n"`, written atomically.
fn save(state: &BTreeMap<String, StoredOverride>, path: &Path) -> io::Result<()> {
    let mut root = Map::new();
    for (k, v) in state {
        let mut entry = Map::new();
        entry.insert("mode".into(), Value::String(v.mode.clone()));
        entry.insert("touchedAt".into(), Value::String(v.touched_at.clone()));
        root.insert(k.clone(), Value::Object(entry));
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| io::Error::other(e.to_string()))?;
    text.push('\n');
    write_file_atomic(path, &text)
}

/// Is `entry` still live within the sliding idle TTL?
fn active(entry: Option<&StoredOverride>, ttl_ms: f64, now_ms: f64) -> bool {
    let Some(entry) = entry else { return false };
    let Some(touched) = js::parse_iso(&entry.touched_at) else {
        return false;
    };
    now_ms - touched <= ttl_ms
}

/// Read the override for a conversation (expires lazily on read; slides the
/// window forward when live).
pub fn get_coder_swap_override(
    persona: &str,
    conversation: &str,
    ttl_ms: Option<f64>,
    now_ms: Option<f64>,
) -> io::Result<Option<CoderSwapMode>> {
    get_coder_swap_override_at(
        &coder_swap_state_path(),
        persona,
        conversation,
        ttl_ms,
        now_ms,
    )
}

pub fn get_coder_swap_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    ttl_ms: Option<f64>,
    now_ms: Option<f64>,
) -> io::Result<Option<CoderSwapMode>> {
    let ttl_ms = ttl_ms.unwrap_or(DEFAULT_CODER_SWAP_OVERRIDE_TTL_MS);
    let now_ms = now_ms.unwrap_or_else(js::now_ms);
    let mut state = load(path)?;
    let k = key(persona, conversation);
    let entry = state.get(&k).cloned();
    if !active(entry.as_ref(), ttl_ms, now_ms) {
        if entry.is_some() {
            state.remove(&k);
            save(&state, path)?;
        }
        return Ok(None);
    }
    let Some(entry) = state.get_mut(&k) else {
        return Ok(None);
    };
    // Slide the idle window: this consult IS conversation activity.
    entry.touched_at = js::iso(now_ms);
    let mode = entry.mode.clone();
    save(&state, path)?;
    Ok(CoderSwapMode::parse(&mode))
}

/// Force the override to "on" or "off" for a conversation.
pub fn set_coder_swap_override(
    persona: &str,
    conversation: &str,
    mode: CoderSwapMode,
    now_ms: Option<f64>,
) -> io::Result<()> {
    set_coder_swap_override_at(
        &coder_swap_state_path(),
        persona,
        conversation,
        mode,
        now_ms,
    )
}

pub fn set_coder_swap_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    mode: CoderSwapMode,
    now_ms: Option<f64>,
) -> io::Result<()> {
    let mut state = load(path)?;
    state.insert(
        key(persona, conversation),
        StoredOverride {
            mode: mode.as_str().to_string(),
            touched_at: js::iso(now_ms.unwrap_or_else(js::now_ms)),
        },
    );
    save(&state, path)
}

/// Clear the override → the conversation defers to the scorer.
pub fn clear_coder_swap_override(persona: &str, conversation: &str) -> io::Result<()> {
    clear_coder_swap_override_at(&coder_swap_state_path(), persona, conversation)
}

pub fn clear_coder_swap_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
) -> io::Result<()> {
    let mut state = load(path)?;
    state.remove(&key(persona, conversation));
    save(&state, path)
}

/// Apply a normalized request: "on"/"off" persist; "default" clears.
pub fn apply_coder_swap_request(
    persona: &str,
    conversation: &str,
    request: CoderSwapRequest,
    now_ms: Option<f64>,
) -> io::Result<()> {
    apply_coder_swap_request_at(
        &coder_swap_state_path(),
        persona,
        conversation,
        request,
        now_ms,
    )
}

pub fn apply_coder_swap_request_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    request: CoderSwapRequest,
    now_ms: Option<f64>,
) -> io::Result<()> {
    match request {
        CoderSwapRequest::Default => clear_coder_swap_override_at(path, persona, conversation),
        CoderSwapRequest::On => {
            set_coder_swap_override_at(path, persona, conversation, CoderSwapMode::On, now_ms)
        }
        CoderSwapRequest::Off => {
            set_coder_swap_override_at(path, persona, conversation, CoderSwapMode::Off, now_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_state() -> (PathBuf, TempDir) {
        let mut p = std::env::temp_dir();
        static N: AtomicUsize = AtomicUsize::new(0);
        p.push(format!(
            "phantombot-coder-swap-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        (p.join("state.json"), TempDir(p))
    }

    #[test]
    fn trips_on_coding_signals() {
        let cases = [
            "take a look at https://github.com/phantomyard/phantombot/pull/195",
            "review gitlab.com/acme/app/-/merge_requests/42 please",
            "see bitbucket.org/x/y/pull-requests/7",
            "can you open a pull request for this",
            "do a code review on the auth module",
            "refactor the auth code in src",
            "puedes revisar el código en src",
            "kun je de code in deze repo nakijken",
            "fix the bug in src/parser.ts",
            "big refactor across the whole codebase",
        ];
        for text in cases {
            assert!(
                score_coding_intent(text).score >= CODER_SWAP_THRESHOLD,
                "{text} -> {:?}",
                score_coding_intent(text)
            );
        }
    }

    #[test]
    fn stays_below_threshold_for_chat() {
        let cases = [
            "pull up my calendar for tomorrow",
            "where's the nearest bank branch",
            "what's the dress code for the dinner",
            "what is git anyway",
            "how's the weather looking this weekend",
            "show me the repo list",
            "fix the bug in the parse function",
        ];
        for text in cases {
            assert!(
                score_coding_intent(text).score < CODER_SWAP_THRESHOLD,
                "{text} -> {:?}",
                score_coding_intent(text)
            );
        }
    }

    #[test]
    fn distinct_dedup_counts_once() {
        let once = score_coding_intent("code");
        let many = score_coding_intent("code code code code code");
        assert_eq!(many.score, once.score);
        assert_eq!(many.hits, once.hits);
    }

    #[test]
    fn empty_input_scores_zero() {
        assert_eq!(score_coding_intent("").score, 0);
        assert_eq!(score_coding_intent("   ").score, 0);
    }

    #[test]
    fn hard_trigger_trips_alone_and_folds_into_flat_sum() {
        assert!(score_coding_intent("merge request").score >= CODER_SWAP_THRESHOLD);
        assert!(score_coding_intent("merge request").score >= 100);
    }

    #[test]
    fn accented_words_are_bounded_correctly() {
        assert!(score_coding_intent("revisar el código")
            .hits
            .contains(&"code"));
    }

    #[test]
    fn analyze_turn_splits_hard_from_soft() {
        let t = analyze_turn("see https://example.com/x/y/pull/9");
        assert!(t.hard);
        assert_eq!(t.soft, 0);
        let t = analyze_turn("refactor the auth code in src");
        assert!(!t.hard);
        assert!(t.soft >= CONTEXT_DEFAULTS.saturation);
    }

    fn ctx(texts: &[&str]) -> ContextScore {
        let v: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
        score_coding_context(&v, &CONTEXT_DEFAULTS)
    }

    #[test]
    fn single_coding_message_swaps() {
        assert!(ctx(&["refactor the auth code in src"]).swap);
    }

    #[test]
    fn single_weak_followup_does_not_swap() {
        assert!(!ctx(&["what about the error handling in the second commit"]).swap);
    }

    #[test]
    fn weak_followup_swaps_in_context() {
        let code = "refactor the auth code in src";
        let followup = "what about the error handling in the second commit";
        assert!(!ctx(&[followup]).swap);
        assert!(ctx(&[code, code, followup]).swap);
    }

    #[test]
    fn hard_carries_then_releases() {
        let pr = "please review this pull request github.com/x/y/pull/12";
        let followup = "what about the error handling in the second commit";
        let chat = "what's for dinner tonight";
        assert!(ctx(&[pr, followup, followup, followup]).swap);
        assert!(!ctx(&[pr, chat, chat, chat, chat]).swap);
    }

    #[test]
    fn flip_back_after_coding_session() {
        let code = "refactor the auth code in src";
        let chat = "what's for dinner tonight";
        assert!(!ctx(&[code, code, code, chat]).swap);
    }

    #[test]
    fn evidence_prior_scales_with_turns() {
        let weak_code = "show me the repo";
        assert!(!ctx(&[weak_code]).swap);
        let sustained = ctx(&[weak_code; 6]);
        assert!(sustained.intensity > ctx(&[weak_code]).intensity);
    }

    #[test]
    fn intensity_is_bounded_proportion() {
        let hot = ctx(&["refactor the auth code in src"; 6]);
        assert!(hot.intensity > 0.0);
        assert!(hot.intensity < 1.0);
    }

    #[test]
    fn per_turn_ages_current_message_at_zero() {
        let c = ctx(&["what's for dinner tonight", "refactor the auth code in src"]);
        assert_eq!(c.per_turn.last().unwrap().age, 0);
        assert_eq!(c.per_turn[0].age, 1);
    }

    #[test]
    fn resolve_with_history_keeps_coding_brain_for_followup() {
        let history = vec![
            ConversationTurn {
                role: TurnRole::User,
                text: "refactor the auth code in src".into(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                text: "done, here's the diff ...".into(),
            },
        ];
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "what about the error handling in the second commit",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: Some(&history),
            context: None,
        });
        assert!(d.swapped);
        assert_eq!(d.model.as_deref(), Some("glm-5.3"));
        assert!(
            d.reason.starts_with("intensity:")
                || d.reason.starts_with("hard-carry:")
                || d.reason.starts_with("anchor-carry:"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn resolve_ignores_assistant_turns() {
        let history = vec![ConversationTurn {
            role: TurnRole::Assistant,
            text: "refactor the code in src/foo.ts".into(),
        }];
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "what's for dinner tonight",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: Some(&history),
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.model.as_deref(), Some("gpt-5.2"));
    }

    #[test]
    fn resolve_override_wins_over_context() {
        let history = vec![ConversationTurn {
            role: TurnRole::User,
            text: "hello".into(),
        }];
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "hi there",
            override_mode: Some(CoderSwapMode::On),
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: Some(&history),
            context: None,
        });
        assert!(d.swapped);
    }

    #[test]
    fn resolve_without_coding_model_never_swaps() {
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "refactor the whole codebase in src",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: None,
            threshold: None,
            history: None,
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.model.as_deref(), Some("gpt-5.2"));
        assert_eq!(d.reason, "no-coding-model");
    }

    #[test]
    fn resolve_equal_models_skip_the_subsystem() {
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "refactor the whole codebase in src",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: Some("gpt-5.2"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.reason, "coder-equals-primary");
        assert_eq!(d.score, 0);

        let d = resolve_swap_model(&ResolveSwapInput {
            text: "hi there",
            override_mode: Some(CoderSwapMode::On),
            primary_model: Some("gpt-5.2"),
            coding_model: Some("gpt-5.2"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.reason, "coder-equals-primary");
    }

    #[test]
    fn resolve_flat_path_and_overrides() {
        let d = resolve_swap_model(&ResolveSwapInput {
            text: "refactor the auth code in src",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(d.swapped);
        assert_eq!(d.model.as_deref(), Some("glm-5.3"));

        let d = resolve_swap_model(&ResolveSwapInput {
            text: "what's on my calendar today",
            override_mode: None,
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.model.as_deref(), Some("gpt-5.2"));

        let d = resolve_swap_model(&ResolveSwapInput {
            text: "hi there",
            override_mode: Some(CoderSwapMode::On),
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(d.swapped);
        assert_eq!(d.model.as_deref(), Some("glm-5.3"));

        let d = resolve_swap_model(&ResolveSwapInput {
            text: "refactor the whole codebase in src",
            override_mode: Some(CoderSwapMode::Off),
            primary_model: Some("gpt-5.2"),
            coding_model: Some("glm-5.3"),
            threshold: None,
            history: None,
            context: None,
        });
        assert!(!d.swapped);
        assert_eq!(d.model.as_deref(), Some("gpt-5.2"));
    }

    #[test]
    fn resolve_honours_custom_threshold() {
        let text = "show me the repo";
        let at = |threshold: i32| {
            resolve_swap_model(&ResolveSwapInput {
                text,
                override_mode: None,
                primary_model: Some("gpt-5.2"),
                coding_model: Some("glm-5.3"),
                threshold: Some(threshold),
                history: None,
                context: None,
            })
            .swapped
        };
        assert!(at(2));
        assert!(!at(3));
    }

    #[test]
    fn normalize_request_synonyms() {
        assert_eq!(
            normalize_coder_swap_request("on"),
            Some(CoderSwapRequest::On)
        );
        assert_eq!(
            normalize_coder_swap_request("force"),
            Some(CoderSwapRequest::On)
        );
        assert_eq!(
            normalize_coder_swap_request("off"),
            Some(CoderSwapRequest::Off)
        );
        assert_eq!(
            normalize_coder_swap_request("no"),
            Some(CoderSwapRequest::Off)
        );
        assert_eq!(
            normalize_coder_swap_request("default"),
            Some(CoderSwapRequest::Default)
        );
        assert_eq!(
            normalize_coder_swap_request("auto"),
            Some(CoderSwapRequest::Default)
        );
        assert_eq!(
            normalize_coder_swap_request(""),
            Some(CoderSwapRequest::Default)
        );
        assert_eq!(normalize_coder_swap_request("maybe"), None);
    }

    #[test]
    fn state_path_honours_env_override() {
        let dir = PathBuf::from("/tmp/x");
        assert_eq!(
            coder_swap_state_path_for(Some(OsStr::new("/tmp/x/state.json"))),
            dir.join("state.json")
        );
        let default = coder_swap_state_path_for(None);
        assert!(default.ends_with("phantombot/coder-swap-overrides.json"));
    }

    #[test]
    fn override_store_round_trip() {
        let (path, _tmp) = temp_state();
        let who = ("lena", "telegram:1");
        assert_eq!(
            get_coder_swap_override_at(&path, who.0, who.1, None, None).unwrap(),
            None
        );
        set_coder_swap_override_at(&path, who.0, who.1, CoderSwapMode::On, None).unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, who.0, who.1, None, None).unwrap(),
            Some(CoderSwapMode::On)
        );
        set_coder_swap_override_at(&path, who.0, who.1, CoderSwapMode::Off, None).unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, who.0, who.1, None, None).unwrap(),
            Some(CoderSwapMode::Off)
        );
        clear_coder_swap_override_at(&path, who.0, who.1).unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, who.0, who.1, None, None).unwrap(),
            None
        );
    }

    #[test]
    fn apply_request_default_clears() {
        let (path, _tmp) = temp_state();
        apply_coder_swap_request_at(&path, "lena", "telegram:1", CoderSwapRequest::On, None)
            .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, None).unwrap(),
            Some(CoderSwapMode::On)
        );
        apply_coder_swap_request_at(&path, "lena", "telegram:1", CoderSwapRequest::Default, None)
            .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, None).unwrap(),
            None
        );
    }

    #[test]
    fn overrides_are_scoped_per_persona_and_conversation() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, None).unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "kai", "telegram:1", None, None).unwrap(),
            None
        );
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:2", None, None).unwrap(),
            None
        );
    }

    #[test]
    fn override_keys_do_not_collide_on_spaces() {
        assert_ne!(key("a b", "c"), key("a", "b c"));
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "a b", "c", CoderSwapMode::On, None).unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "a", "b c", None, None).unwrap(),
            None
        );
    }

    const T0: f64 = 1_782_302_400_000.0; // 2026-06-24T12:00:00.000Z
    const MIN: f64 = 60_000.0;

    #[test]
    fn default_ttl_is_ten_minutes() {
        assert_eq!(DEFAULT_CODER_SWAP_OVERRIDE_TTL_MS, 600_000.0);
    }

    #[test]
    fn override_is_live_within_idle_window() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, Some(T0))
            .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, Some(T0 + 9.0 * MIN))
                .unwrap(),
            Some(CoderSwapMode::On)
        );
    }

    #[test]
    fn override_releases_after_idle_ttl_and_is_pruned() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, Some(T0))
            .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, Some(T0 + 11.0 * MIN))
                .unwrap(),
            None
        );
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw.as_object().unwrap().len(), 0);
    }

    #[test]
    fn idle_window_slides_on_each_active_read() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, Some(T0))
            .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, Some(T0 + 8.0 * MIN))
                .unwrap(),
            Some(CoderSwapMode::On)
        );
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, Some(T0 + 16.0 * MIN))
                .unwrap(),
            Some(CoderSwapMode::On)
        );
    }

    #[test]
    fn reissuing_override_refreshes_the_window() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, Some(T0))
            .unwrap();
        set_coder_swap_override_at(
            &path,
            "lena",
            "telegram:1",
            CoderSwapMode::On,
            Some(T0 + 8.0 * MIN),
        )
        .unwrap();
        assert_eq!(
            get_coder_swap_override_at(&path, "lena", "telegram:1", None, Some(T0 + 17.0 * MIN))
                .unwrap(),
            Some(CoderSwapMode::On)
        );
    }

    #[test]
    fn stored_file_shape_matches_ts() {
        let (path, _tmp) = temp_state();
        set_coder_swap_override_at(&path, "lena", "telegram:1", CoderSwapMode::On, Some(T0))
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "{\n  \"lena\\u0000telegram:1\": {\n    \"mode\": \"on\",\n    \"touchedAt\": \"2026-06-24T12:00:00.000Z\"\n  }\n}\n"
        );
    }
}

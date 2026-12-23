//! Screen — the searchable list picker (`src/tui/screens/SearchList.tsx`), R8.
//!
//! Pi's provider catalogue is long and OpenRouter's model list is longer, so a
//! plain list picker both lags the renderer and buries the row the user wants.
//! This screen puts a search box on top, filters as you type and renders at
//! most a [`WINDOW`]-row slice around the cursor, so a thousand options cost
//! the same as fifty.
//!
//! Typing IS the search: there is no focus state. A pasted chunk filters in
//! one go, and a newline inside a chunk is whitespace here (this box filters,
//! it does not answer). When the query matches nothing the list degrades to a
//! free-text row offering the trimmed query itself, so a model id can still be
//! entered by hand. `esc` cancels to `undefined`, like every picker.

use super::canvas::Canvas;
use super::choose::ChooseOption;
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::wrap_text;
use super::markdown;
use super::theme::*;

/// How many rows may render at once: a window, not a virtual list.
pub const WINDOW: usize = 50;

/// The question: title, options, and an optional banner + description.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchListRequest {
    pub title: String,
    /// What the current list is FOR ("Selecting the VISION model") — always
    /// visible, so a multi-slot flow never leaves the user guessing.
    pub banner: Option<String>,
    pub description: Option<String>,
    pub options: Vec<ChooseOption>,
    /// Value the cursor starts on — the setting's current value, when there is one.
    pub initial: Option<String>,
}

/// The screen state: the search query and the cursor over the FILTERED list.
///
/// `index` is signed on purpose: down-arrow on an empty match list sets it to
/// `-1` in the TS screen (`Math.min(filtered.length - 1, at + 1)`), which
/// leaves no row selected until the next move resets it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchListState {
    pub query: String,
    pub index: i64,
}

impl SearchListState {
    /// Initial state: the cursor on `initial` when it is listed, else row 0.
    pub fn for_request(request: &SearchListRequest) -> Self {
        let at = match &request.initial {
            Some(initial) => request
                .options
                .iter()
                .position(|o| &o.value == initial)
                .map(|i| i as i64)
                .unwrap_or(0),
            None => 0,
        };
        SearchListState {
            query: String::new(),
            index: at,
        }
    }
}

/// `useInput` key class for this screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchListKey {
    Escape,
    UpArrow,
    DownArrow,
    Backspace,
    Delete,
    Return,
    /// A printable chunk carrying no ctrl/meta modifier (a key or a paste,
    /// newlines included).
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchListAction {
    /// `esc`: `onAnswer(undefined)` — cancel, never a fall-through answer.
    Back,
    /// A picked option value, or the trimmed free-text query.
    Answer(String),
}

/// All-matching-words case-insensitive filter over label + value + hint.
///
/// Words rather than the whole query, so `openrouter claude` finds
/// `openrouter/~anthropic/claude-...` without needing exact adjacency.
fn filter_words(query: &str) -> Vec<String> {
    query.split_whitespace().map(|w| w.to_lowercase()).collect()
}

fn matches(option: &ChooseOption, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {} {}",
        option.label,
        option.value,
        option.hint.as_deref().unwrap_or("")
    )
    .to_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

/// The options the query keeps, in list order.
pub fn filtered<'a>(request: &'a SearchListRequest, query: &str) -> Vec<&'a ChooseOption> {
    let words = filter_words(query);
    request
        .options
        .iter()
        .filter(|o| matches(o, &words))
        .collect()
}

/// The cursor over the filtered list: a shrinking list clamps it.
fn at(state: &SearchListState, len: usize) -> i64 {
    state.index.min(len.saturating_sub(1) as i64)
}

/// First row of the rendered window, mirrored from the TS arithmetic.
fn window_lo(at: i64, len: usize) -> usize {
    let lo = (at - (WINDOW / 2) as i64).min(len as i64 - WINDOW as i64);
    lo.max(0) as usize
}

/// Apply one keypress exactly as `SearchList.tsx`'s `useInput` does.
pub fn apply_key(
    state: &mut SearchListState,
    request: &SearchListRequest,
    key: SearchListKey,
) -> Option<SearchListAction> {
    match key {
        SearchListKey::Escape => Some(SearchListAction::Back),
        SearchListKey::UpArrow => {
            let len = filtered(request, &state.query).len();
            state.index = (at(state, len) - 1).max(0);
            None
        }
        SearchListKey::DownArrow => {
            let len = filtered(request, &state.query).len();
            state.index = (len as i64 - 1).min(at(state, len) + 1);
            None
        }
        SearchListKey::Backspace | SearchListKey::Delete => {
            state.query.pop();
            None
        }
        SearchListKey::Return => {
            let options = filtered(request, &state.query);
            if !state.query.trim().is_empty() && options.is_empty() {
                return Some(SearchListAction::Answer(state.query.trim().to_string()));
            }
            let at = at(state, options.len());
            if at >= 0 {
                options
                    .get(at as usize)
                    .map(|o| SearchListAction::Answer(o.value.clone()))
            } else {
                None
            }
        }
        SearchListKey::Char(chunk) => {
            // A newline inside a chunk is whitespace here, not a submit.
            let text = chunk.replace("\r\n", " ").replace(['\r', '\n'], " ");
            if !text.is_empty() {
                state.query.push_str(&text);
                state.index = 0;
            }
            None
        }
        SearchListKey::Other => None,
    }
}

const FOOTER_TYPE: FooterKey = FooterKey {
    icon: Some(BADGE_MOVE),
    key: "type",
    label: "Search",
};
const FOOTER_SELECT: FooterKey = FooterKey {
    icon: Some(BADGE_MOVE),
    key: "↑↓",
    label: "Select",
};
const FOOTER_CONTINUE: FooterKey = FooterKey {
    icon: Some(BADGE_CONTINUE),
    key: "↵",
    label: "Continue",
};
const FOOTER_BACK: FooterKey = FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
};

/// Render the picker into a fresh `cols` x `rows` canvas.
pub fn render_search_list(
    request: &SearchListRequest,
    state: &SearchListState,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let options = filtered(request, &state.query);
    let len = options.len();
    let at = at(state, len);
    let lo = window_lo(at, len);
    let free_text = !state.query.trim().is_empty() && len == 0;

    let footer = [FOOTER_TYPE, FOOTER_SELECT, FOOTER_CONTINUE, FOOTER_BACK];
    let spec = FrameSpec {
        title: &["configure", "search"],
        status: Some(format!("{len}/{}", request.options.len())),
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    canvas.put(left, y, &request.title);
    y += 1;

    if let Some(banner) = &request.banner {
        for line in wrap_text(banner, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put(left, y, &line);
            y += 1;
        }
    }
    if let Some(description) = &request.description {
        for line in wrap_text(description, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put(left, y, &line);
            y += 1;
        }
    }

    // marginTop 1 on the search box.
    y += 1;
    if y < body.bottom {
        canvas.put(left, y, &format!("Search: {}▊", state.query));
        y += 1;
    }

    // marginTop 1 on the list box.
    y += 1;
    if free_text {
        if y < body.bottom {
            canvas.put(
                left,
                y,
                &format!(
                    "{GLYPH_SELECTED} use \"{}\" as typed — no list entry matches",
                    state.query.trim()
                ),
            );
        }
        return canvas;
    }

    let end = (lo + WINDOW).min(len);
    let current = request.initial.as_deref().filter(|s| !s.is_empty());
    for (i, option) in options[lo..end].iter().enumerate() {
        if y >= body.bottom {
            break;
        }
        let selected = lo as i64 + i as i64 == at;
        canvas.put(left, y, if selected { GLYPH_SELECTED } else { " " });
        let mut x = left + 2;
        canvas.put(x, y, &option.label);
        x += markdown::text_width(&option.label);
        if current == Some(option.value.as_str()) {
            let marker = " (current)";
            canvas.put(x, y, marker);
            x += markdown::text_width(marker);
        }
        if let Some(hint) = &option.hint {
            canvas.put(x, y, &format!(" ({hint})"));
        }
        y += 1;
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";

    fn many() -> SearchListRequest {
        SearchListRequest {
            title: "Pi model".to_string(),
            banner: None,
            description: None,
            initial: Some("model-7".to_string()),
            options: (0..300)
                .map(|i| ChooseOption {
                    value: format!("model-{i}"),
                    label: format!("org/model-{i}"),
                    hint: match i {
                        7 => Some("vision".to_string()),
                        55 => Some("cheap".to_string()),
                        _ => None,
                    },
                })
                .collect(),
        }
    }

    fn short() -> SearchListRequest {
        SearchListRequest {
            title: "Which brain".to_string(),
            banner: None,
            description: None,
            initial: None,
            options: vec![
                ChooseOption {
                    value: "a".to_string(),
                    label: "Option A".to_string(),
                    hint: None,
                },
                ChooseOption {
                    value: "b".to_string(),
                    label: "Option B".to_string(),
                    hint: Some("the b one".to_string()),
                },
                ChooseOption {
                    value: "c".to_string(),
                    label: "Option C".to_string(),
                    hint: None,
                },
            ],
        }
    }

    fn typed(state: &mut SearchListState, request: &SearchListRequest, text: &str) {
        apply_key(state, request, SearchListKey::Char(text.to_string()));
    }

    #[test]
    fn initial_value_places_the_cursor_and_marks_current() {
        let req = many();
        let state = SearchListState::for_request(&req);
        assert_eq!(state.index, 7);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        let head = canvas.line(0);
        assert!(head.starts_with(" phantombot v0.1.0-dev ▸ configure ▸ search"));
        assert!(head.ends_with("300/300"));
        assert_eq!(canvas.line(2), " Pi model");
        assert_eq!(canvas.line(4), " Search: ▊");
        assert_eq!(canvas.line(6), "   org/model-0");
        // Row 6 is model-0; the selected row is 6 + 7.
        assert_eq!(canvas.line(13), " ▸ org/model-7 (current) (vision)");
        assert_eq!(canvas.line(55), "   org/model-49");
        assert_eq!(
            canvas.line(118),
            " ⇅ type Search ⇅ ↑↓ Select → ↵ Continue ← esc Back"
        );
    }

    #[test]
    fn window_follows_the_cursor_and_centres_it() {
        let mut req = many();
        req.initial = Some("model-65".to_string());
        let state = SearchListState::for_request(&req);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        // lo = 65 - 25 = 40, so model-40 opens the window and model-65 sits mid-list.
        assert_eq!(canvas.line(6), "   org/model-40");
        assert_eq!(canvas.line(31), " ▸ org/model-65 (current)");
        assert_eq!(canvas.line(55), "   org/model-89");

        let mut req = many();
        req.initial = Some("model-299".to_string());
        let state = SearchListState::for_request(&req);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        // Last window: lo = total - WINDOW = 250.
        assert_eq!(canvas.line(6), "   org/model-250");
        assert_eq!(canvas.line(55), " ▸ org/model-299 (current)");
    }

    #[test]
    fn typing_filters_counts_and_resets_the_cursor() {
        let req = many();
        let mut state = SearchListState::for_request(&req);
        typed(&mut state, &req, "model-29");
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert!(canvas.line(0).ends_with("11/300"));
        assert_eq!(canvas.line(2), " Pi model");
        assert_eq!(canvas.line(4), " Search: model-29▊");
        assert_eq!(canvas.line(6), " ▸ org/model-29");
        assert_eq!(canvas.line(7), "   org/model-290");
        assert_eq!(canvas.line(16), "   org/model-299");
        assert_eq!(canvas.line(17), "");

        apply_key(&mut state, &req, SearchListKey::Backspace);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert!(canvas.line(0).ends_with("111/300"));
    }

    #[test]
    fn no_match_degrades_to_a_free_text_row_and_answers_it() {
        let req = many();
        let mut state = SearchListState::for_request(&req);
        typed(&mut state, &req, "gpt-5.2");
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert!(canvas.line(0).ends_with("0/300"));
        assert_eq!(
            canvas.line(6),
            " ▸ use \"gpt-5.2\" as typed — no list entry matches"
        );
        assert_eq!(
            apply_key(&mut state, &req, SearchListKey::Return),
            Some(SearchListAction::Answer("gpt-5.2".to_string()))
        );
    }

    #[test]
    fn a_newline_inside_a_chunk_is_search_text_not_a_submit() {
        let req = many();
        let mut state = SearchListState::for_request(&req);
        typed(&mut state, &req, "model-4\ntrailing");
        assert_eq!(state.query, "model-4 trailing");
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert_eq!(canvas.line(4), " Search: model-4 trailing▊");
        assert_eq!(
            canvas.line(6),
            " ▸ use \"model-4 trailing\" as typed — no list entry matches"
        );
    }

    #[test]
    fn arrows_clamp_and_move_over_the_filtered_list() {
        let req = short();
        let mut state = SearchListState::for_request(&req);
        let down = search_key(&mut state, &req, SearchListKey::DownArrow);
        assert_eq!(down, None);
        assert_eq!(state.index, 1);
        // Clamping at the last row.
        for _ in 0..4 {
            search_key(&mut state, &req, SearchListKey::DownArrow);
        }
        assert_eq!(state.index, 2);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert_eq!(canvas.line(8), " ▸ Option C");
        search_key(&mut state, &req, SearchListKey::UpArrow);
        assert_eq!(state.index, 1);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        // An unselected row still shows its hint; the current marker only on a match.
        assert_eq!(canvas.line(7), " ▸ Option B (the b one)");
        assert_eq!(
            apply_key(&mut state, &req, SearchListKey::Return),
            Some(SearchListAction::Answer("b".to_string()))
        );
    }

    #[test]
    fn escape_cancels_and_keep_current_value_on_enter() {
        let mut req = short();
        req.initial = Some("c".to_string());
        let mut state = SearchListState::for_request(&req);
        assert_eq!(state.index, 2);
        assert_eq!(
            apply_key(&mut state, &req, SearchListKey::Return),
            Some(SearchListAction::Answer("c".to_string()))
        );
        assert_eq!(
            apply_key(&mut state, &req, SearchListKey::Escape),
            Some(SearchListAction::Back)
        );
    }

    #[test]
    fn empty_options_fallback_to_free_text_only_once_typed() {
        let req = SearchListRequest {
            title: "Custom".to_string(),
            ..Default::default()
        };
        let mut state = SearchListState::for_request(&req);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert!(canvas.line(0).ends_with("0/0"));
        assert_eq!(canvas.line(6), "");
        // Down on an empty list drives the cursor to -1, as the TS screen does.
        search_key(&mut state, &req, SearchListKey::DownArrow);
        assert_eq!(state.index, -1);
        typed(&mut state, &req, "my-model");
        assert_eq!(state.index, 0);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert_eq!(
            canvas.line(6),
            " ▸ use \"my-model\" as typed — no list entry matches"
        );
    }

    #[test]
    fn whitespace_only_query_keeps_the_full_list() {
        let req = short();
        let mut state = SearchListState::for_request(&req);
        typed(&mut state, &req, "   ");
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert!(canvas.line(0).ends_with("3/3"));
        assert_eq!(canvas.line(4), " Search:    ▊");
        assert_eq!(canvas.line(6), " ▸ Option A");
        assert_eq!(
            apply_key(&mut state, &req, SearchListKey::Return),
            Some(SearchListAction::Answer("a".to_string()))
        );
    }

    #[test]
    fn banner_and_description_sit_between_title_and_search() {
        let mut req = short();
        req.banner = Some("Selecting the PRIMARY model".to_string());
        req.description = Some("Pick the model this slot uses.".to_string());
        req.initial = Some("b".to_string());
        let state = SearchListState::for_request(&req);
        let canvas = render_search_list(&req, &state, VERSION, 100, 120);
        assert_eq!(canvas.line(2), " Which brain");
        assert_eq!(canvas.line(3), " Selecting the PRIMARY model");
        assert_eq!(canvas.line(4), " Pick the model this slot uses.");
        assert_eq!(canvas.line(5), "");
        assert_eq!(canvas.line(6), " Search: ▊");
        assert_eq!(canvas.line(8), "   Option A");
        assert_eq!(canvas.line(9), " ▸ Option B (current) (the b one)");
        assert_eq!(canvas.line(10), "   Option C");
    }

    #[test]
    fn list_clips_at_the_body_bottom_on_a_short_window() {
        let req = many();
        let state = SearchListState::for_request(&req);
        let canvas = render_search_list(&req, &state, VERSION, 100, 40);
        // Body bottom is row 37 (footer at 38): the list stops there, no wrap.
        assert_eq!(canvas.line(6), "   org/model-0");
        assert_eq!(canvas.line(13), " ▸ org/model-7 (current) (vision)");
        assert_eq!(canvas.line(36), "   org/model-30");
        assert_eq!(canvas.line(37), "");
        assert_eq!(
            canvas.line(38),
            " ⇅ type Search ⇅ ↑↓ Select → ↵ Continue ← esc Back"
        );
    }

    fn search_key(
        state: &mut SearchListState,
        request: &SearchListRequest,
        key: SearchListKey,
    ) -> Option<SearchListAction> {
        apply_key(state, request, key)
    }
}

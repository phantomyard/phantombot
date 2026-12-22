//! The stdin tap and the stdin handover (`src/tui/stdinTap.ts`,
//! `src/tui/stdinHandover.ts`).
//!
//! Two halves of one problem: lending the real terminal to a line-mode prompt
//! (or a child process with an inherited stdin) and getting it back intact,
//! so the TUI is never left drawing a live-looking screen that ignores every
//! keystroke.
//!
//! As in [`super::terminal`], nothing here owns a real stream. The decisions
//! are returned as [`StdinEffect`] / [`HandoverEffect`] values for the driver
//! to perform, and every rule is testable without a TTY.

use std::collections::VecDeque;

/// How many raw key chunks the inspector ring keeps (`RAW_RING_MAX`).
pub const RAW_RING_MAX: usize = 12;
/// Events a borrowed stdin is known to leave handlers on.
pub const WATCHED_EVENTS: [&str; 3] = ["data", "keypress", "readable"];
/// How often a borrow re-asserts that stdin is flowing (`pollMs` default).
pub const DEFAULT_POLL_MS: u64 = 50;

/// The JSON string contents of `chunk`, without the surrounding quotes:
/// `JSON.stringify(chunk).slice(1, -1)`. Control bytes stay visible in the
/// key inspector as `\u001b`, `\r`, and so on.
pub fn json_escape_content(chunk: &str) -> String {
    // serde_json and JSON.stringify agree on the short escapes (\b \f \n \r
    // \t), on the lowercase \u00XX form for the other control characters, and
    // on leaving non-ASCII raw.
    let quoted = serde_json::to_string(chunk).unwrap_or_else(|_| "\"\"".to_string());
    quoted[1..quoted.len() - 1].to_string()
}

/// The raw-key ring the chat inspector reads: the most recent chunks, oldest
/// first, JSON-escaped so control bytes are visible.
#[derive(Debug, Default)]
pub struct RawKeyFeed {
    ring: VecDeque<String>,
}

impl RawKeyFeed {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one chunk as the terminal sent it. A chunk may batch several
    /// escape sequences, and is kept whole.
    pub fn record(&mut self, chunk: &str) {
        self.ring.push_back(json_escape_content(chunk));
        while self.ring.len() > RAW_RING_MAX {
            self.ring.pop_front();
        }
    }

    /// Most recent chunks, oldest first.
    pub fn recent(&self) -> Vec<String> {
        self.ring.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

/// One call the owner of the real stdin has to make on the TUI's behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdinEffect {
    AddDataListener,
    RemoveDataListener,
    SetRawMode(bool),
    Resume,
    Pause,
    Unref,
}

/// The filtered view of the real stdin that the renderer reads from.
///
/// The TS module hands back a `PassThrough` standing in front of `process.stdin`
/// and delegates `isTTY`, `setRawMode`, `ref`/`unref` to the real stream. Here
/// the tap holds only the state and returns the effects to apply; the driver
/// owns the stream plumbing.
///
/// Without a TTY the tap is the identity — no filtering, no effects, and the
/// caller reads the real stdin directly (`is_filtering() == false`), exactly as
/// TS returns the real stdin untouched.
#[derive(Debug)]
pub struct StdinTap {
    tty: bool,
    forwarding: bool,
    torn: bool,
    feed: RawKeyFeed,
}

impl StdinTap {
    /// Install over a real stdin that reports `is_tty`. Attaches the tap's
    /// `data` listener at once when there is a TTY.
    pub fn install(is_tty: bool) -> (Self, Vec<StdinEffect>) {
        let tap = Self {
            tty: is_tty,
            forwarding: is_tty,
            torn: false,
            feed: RawKeyFeed::new(),
        };
        let effects = if is_tty {
            vec![StdinEffect::AddDataListener]
        } else {
            Vec::new()
        };
        (tap, effects)
    }

    /// Whether chunks go through [`Self::on_chunk`]; false for the no-TTY
    /// identity tap.
    pub fn is_filtering(&self) -> bool {
        self.tty
    }

    pub fn forwarding(&self) -> bool {
        self.forwarding
    }

    pub fn torn(&self) -> bool {
        self.torn
    }

    pub fn feed(&self) -> &RawKeyFeed {
        &self.feed
    }

    /// Hand the real stdin to a line-mode prompt (`false`) or take it back
    /// (`true`).
    ///
    /// Taking it back restores raw mode and calls `resume()` on the real
    /// stdin: a readline close, or a child with an inherited stdin, leaves the
    /// stream paused, and a paused stdin never emits `data` again — the app
    /// would come back from the prompt deaf to every keystroke while still
    /// drawing perfectly.
    pub fn set_forwarding(&mut self, on: bool) -> Vec<StdinEffect> {
        if !self.tty || on == self.forwarding {
            return Vec::new();
        }
        self.forwarding = on;
        if on {
            vec![
                StdinEffect::SetRawMode(true),
                StdinEffect::AddDataListener,
                StdinEffect::Resume,
            ]
        } else {
            // The prompt wants a cooked terminal; the TUI is not reading
            // anyway.
            vec![
                StdinEffect::RemoveDataListener,
                StdinEffect::SetRawMode(false),
            ]
        }
    }

    /// A chunk arriving on the real stdin while forwarding: record it in the
    /// key feed and return the bytes to write into the filtered stream. An
    /// empty chunk is neither recorded nor forwarded.
    pub fn on_chunk(&mut self, chunk: &str) -> Option<String> {
        if !self.tty || !self.forwarding || chunk.is_empty() {
            return None;
        }
        self.feed.record(chunk);
        Some(chunk.to_string())
    }

    /// Release the real stdin. Idempotent; call it from every exit path.
    ///
    /// Removing the `data` listener is not enough: the renderer holds the
    /// filtered stream, so the cleanup it does on exit lands on the filter,
    /// not on the resumed TTY. A resumed TTY is a referenced handle, so the
    /// stream has to be paused and unreferenced or the process never exits.
    pub fn teardown(&mut self) -> Vec<StdinEffect> {
        if !self.tty || self.torn {
            return Vec::new();
        }
        self.torn = true;
        vec![
            StdinEffect::RemoveDataListener,
            StdinEffect::SetRawMode(false),
            StdinEffect::Pause,
            StdinEffect::Unref,
        ]
    }
}

/// A listener on the real stdin as the driver identifies it: the event name
/// and the identity of the function registered on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub event: String,
    pub id: u64,
}

impl Listener {
    pub fn new(event: &str, id: u64) -> Self {
        Self {
            event: event.to_string(),
            id,
        }
    }
}

/// What a borrow does to the terminal while it is out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoverEffect {
    Resume,
    ClearTimer,
    RemoveListener(String, u64),
}

/// Snapshot stdin's listeners so whatever a borrower leaves behind can be
/// removed. Only the watched events count: the rule is deliberately narrow —
/// restore the listener set to exactly what it was before the prompt ran, and
/// never remove a listener that was already there.
#[derive(Debug, Default)]
pub struct StdinListeners {
    before: Vec<Listener>,
}

impl StdinListeners {
    pub fn capture(current: &[Listener]) -> Self {
        Self {
            before: current
                .iter()
                .filter(|l| WATCHED_EVENTS.contains(&l.event.as_str()))
                .cloned()
                .collect(),
        }
    }

    /// Listeners present now that were not there at capture time, grouped in
    /// the order [`WATCHED_EVENTS`] lists the events.
    pub fn stale(&self, current: &[Listener]) -> Vec<Listener> {
        let mut out = Vec::new();
        for event in WATCHED_EVENTS {
            for listener in current.iter().filter(|l| l.event == event) {
                if !self.before.contains(listener) {
                    out.push(listener.clone());
                }
            }
        }
        out
    }
}

/// One borrow of stdin by a prompt or a child process.
///
/// Two things have to happen on the way OUT, not only on the way back: the
/// listener snapshot is taken and the stream is resumed. And because a borrow
/// is not always one prompt (`phantombot harness` asks a sequence, and each
/// readline interface pauses the stream as it closes), the flow is
/// re-asserted on a timer with `tick` for as long as the borrow lasts.
#[derive(Debug)]
pub struct LendStdin {
    listeners: StdinListeners,
    poll_ms: u64,
    ended: bool,
}

impl LendStdin {
    /// Lend the stream: snapshot the listeners and resume before the borrower
    /// reads from it. A prompt that only gets a flowing stream after it has
    /// finished got nothing while it ran.
    pub fn begin(current: &[Listener], poll_ms: Option<u64>) -> (Self, Vec<HandoverEffect>) {
        let lend = Self {
            listeners: StdinListeners::capture(current),
            poll_ms: poll_ms.unwrap_or(DEFAULT_POLL_MS),
            ended: false,
        };
        (lend, vec![HandoverEffect::Resume])
    }

    pub fn poll_ms(&self) -> u64 {
        self.poll_ms
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// One keep-alive tick. `paused` is what the stream's `isPaused()` said:
    /// `None` when the stream has no such method, which resumes — TS compares
    /// `=== false`, so an absent method falls through to `resume()`. Resuming
    /// an already flowing stream is a no-op, and the timer is unref'd so it
    /// can never hold the process open.
    pub fn tick(&mut self, paused: Option<bool>) -> Vec<HandoverEffect> {
        if self.ended || paused == Some(false) {
            return Vec::new();
        }
        vec![HandoverEffect::Resume]
    }

    /// Take the terminal back: stop the timer and remove every listener the
    /// borrower added. Idempotent.
    pub fn end(&mut self, current: &[Listener]) -> Vec<HandoverEffect> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut effects = vec![HandoverEffect::ClearTimer];
        effects.extend(
            self.listeners
                .stale(current)
                .into_iter()
                .map(|l| HandoverEffect::RemoveListener(l.event, l.id)),
        );
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the raw key ring ------------------------------------------------

    #[test]
    fn records_chunks_oldest_first_and_keeps_only_the_last_twelve() {
        let mut feed = RawKeyFeed::new();
        assert!(feed.is_empty());
        for i in 0..14 {
            feed.record(&format!("k{}", i));
        }
        assert_eq!(feed.len(), RAW_RING_MAX);
        let recent = feed.recent();
        assert_eq!(
            recent,
            (2..14).map(|i| format!("k{}", i)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn escapes_control_bytes_like_json_stringify_slice() {
        // Literal expectations, not the helper's own output.
        assert_eq!(json_escape_content("\u{1b}[13;5u"), "\\u001b[13;5u");
        assert_eq!(json_escape_content("\r"), "\\r");
        assert_eq!(json_escape_content("\u{7}"), "\\u0007");
        assert_eq!(json_escape_content("a\"b\\c"), "a\\\"b\\\\c");
        // Non-ASCII stays raw, as JSON.stringify leaves it.
        assert_eq!(json_escape_content("é"), "é");
    }

    // ---- the tap ---------------------------------------------------------

    #[test]
    fn a_non_tty_tap_is_the_identity() {
        let (mut tap, effects) = StdinTap::install(false);
        assert!(effects.is_empty());
        assert!(!tap.is_filtering());
        assert!(tap.set_forwarding(false).is_empty());
        assert_eq!(tap.on_chunk("a"), None);
        assert!(tap.teardown().is_empty());
        assert!(!tap.torn());
    }

    #[test]
    fn a_tty_tap_attaches_a_data_listener_at_install() {
        let (tap, effects) = StdinTap::install(true);
        assert_eq!(effects, vec![StdinEffect::AddDataListener]);
        assert!(tap.is_filtering());
        assert!(tap.forwarding());
    }

    #[test]
    fn detaching_drops_the_listener_and_cooked_mode_and_reattaching_resumes() {
        let (mut tap, _) = StdinTap::install(true);
        // Same state again is a no-op.
        assert!(tap.set_forwarding(true).is_empty());

        assert_eq!(
            tap.set_forwarding(false),
            vec![
                StdinEffect::RemoveDataListener,
                StdinEffect::SetRawMode(false)
            ]
        );
        assert!(!tap.forwarding());
        // Nothing reaches the renderer and nothing is recorded while detached.
        assert_eq!(tap.on_chunk("x"), None);
        assert!(tap.feed().is_empty());

        assert_eq!(
            tap.set_forwarding(true),
            vec![
                StdinEffect::SetRawMode(true),
                StdinEffect::AddDataListener,
                StdinEffect::Resume
            ]
        );
        assert!(tap.forwarding());
    }

    #[test]
    fn forwards_and_records_a_chunk_while_forwarding() {
        let (mut tap, _) = StdinTap::install(true);
        assert_eq!(tap.on_chunk("\u{1b}[A").as_deref(), Some("\u{1b}[A"));
        assert_eq!(tap.feed().recent(), vec!["\\u001b[A".to_string()]);
        // An empty chunk is neither forwarded nor recorded.
        assert_eq!(tap.on_chunk(""), None);
        assert_eq!(tap.feed().len(), 1);
    }

    #[test]
    fn teardown_releases_the_real_stdin_exactly_once() {
        let (mut tap, _) = StdinTap::install(true);
        assert_eq!(
            tap.teardown(),
            vec![
                StdinEffect::RemoveDataListener,
                StdinEffect::SetRawMode(false),
                StdinEffect::Pause,
                StdinEffect::Unref
            ]
        );
        assert!(tap.torn());
        // Leave raw mode before pausing: a paused stream in raw mode would
        // leave the shell in raw mode too.
        assert!(tap.teardown().is_empty());
    }

    // ---- the handover ----------------------------------------------------

    #[test]
    fn resumes_the_stream_before_the_borrower_reads_from_it() {
        let (lend, effects) = LendStdin::begin(&[], None);
        assert_eq!(effects, vec![HandoverEffect::Resume]);
        assert_eq!(lend.poll_ms(), DEFAULT_POLL_MS);
        assert!(!lend.ended());
    }

    #[test]
    fn restores_the_listener_set_the_borrower_changed() {
        let ours = Listener::new("data", 1);
        let (mut lend, _) = LendStdin::begin(std::slice::from_ref(&ours), None);
        // What the borrower left behind.
        let current = vec![
            ours.clone(),
            Listener::new("keypress", 2),
            Listener::new("data", 3),
        ];
        assert_eq!(
            lend.end(&current),
            vec![
                HandoverEffect::ClearTimer,
                HandoverEffect::RemoveListener("data".into(), 3),
                HandoverEffect::RemoveListener("keypress".into(), 2),
            ]
        );
        // A second take-back has nothing left to do.
        assert!(lend.end(&current).is_empty());
    }

    #[test]
    fn ignores_listeners_on_events_it_does_not_watch() {
        let snapshot = StdinListeners::capture(&[Listener::new("exit", 9)]);
        assert!(snapshot.stale(&[Listener::new("exit", 9)]).is_empty());
        // Something that appears on an unwatched event is not ours to remove.
        assert!(snapshot.stale(&[Listener::new("exit", 10)]).is_empty());
        let snapshot = StdinListeners::capture(&[]);
        assert_eq!(
            snapshot.stale(&[Listener::new("readable", 4)]),
            vec![Listener::new("readable", 4)]
        );
    }

    #[test]
    fn re_resumes_a_stream_that_a_closed_prompt_paused() {
        let (mut lend, _) = LendStdin::begin(&[], Some(5));
        assert_eq!(lend.poll_ms(), 5);
        // A clack prompt closed its readline and paused stdin.
        assert_eq!(lend.tick(Some(true)), vec![HandoverEffect::Resume]);
        // Flowing already: resuming would be a no-op, so nothing is asked.
        assert!(lend.tick(Some(false)).is_empty());
        // No isPaused(): TS compares `=== false`, so it falls through to resume.
        assert_eq!(lend.tick(None), vec![HandoverEffect::Resume]);
    }

    #[test]
    fn stops_re_resuming_once_the_terminal_is_taken_back() {
        let (mut lend, _) = LendStdin::begin(&[], Some(5));
        assert_eq!(lend.end(&[]), vec![HandoverEffect::ClearTimer]);
        assert!(lend.ended());
        assert!(lend.tick(Some(true)).is_empty());
        // A second take-back has nothing left to do.
        assert!(lend.end(&[]).is_empty());
    }
}

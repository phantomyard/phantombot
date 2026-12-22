//! The TURN lifecycle, owned by the SESSION rather than any screen
//! (`src/tui/turnRunner.ts`), R8.
//!
//! `ChatScreen` used to keep the turn's controller, in-flight promise and
//! generation counter in screen-local React state; `App` renders screens as an
//! exclusive switch, so navigating away mid-stream unmounted them and a
//! re-submit started a SECOND `session.send()` while the first was still
//! running (both writing the same conversation, out of order), displacing the
//! session's `activeTurn` so `/stop` could no longer abort the older turn
//! (phantombot#604).
//!
//! The session outlives every screen switch, so the turn lifecycle lives next
//! to the transcript it writes: one controller, one in-flight turn, one queued
//! prompt per session. A screen that remounts mid-turn re-attaches through
//! [`TurnStore`] (a plain subscribable, the same contract [`TranscriptStore`]
//! uses), and a prompt typed after a remount interrupts the SAME in-flight
//! turn it always would have — no second generator, no displaced `/stop`.
//!
//! ## Rust translation
//!
//! The TS module is `async` because JavaScript has one thread: `submit` returns
//! a Promise, the harness streams through an `AsyncGenerator`, and timers fire
//! on the event loop. The Rust TUI is a blocking frame loop instead, so the
//! same lifecycle is driven explicitly:
//!
//! - [`TurnRunner::submit`] starts a turn and returns the [`TurnStart`] (its
//!   abort signal and text) for the caller to stream; called while a turn is
//!   running, it aborts that turn with `"interrupt"` and QUEUES the prompt, and
//!   [`TurnRunner::end_turn`] hands back the next [`TurnStart`] once the
//!   interrupted turn has unwound — the same "never two concurrent sends,
//!   history lands in the order it was typed" behaviour;
//! - the stream's events go through [`TurnRunner::handle_event`], the TS
//!   `for await` loop body, field for field (activity line, ordered
//!   text/tool timeline, held tool steps, the authoritative `done` text, the
//!   terminal placeholder);
//! - the TS `setTimeout(…, toolMinMs)` that draws a held tool call is
//!   [`TurnRunner::flush_timers`], called from the UI tick with the current
//!   clock — nothing here sleeps or spawns.
//!
//! Deliberately framework-free and without blocking calls, like the rest of
//! the R8 state layer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use std::collections::BTreeMap;

use super::chat::{format_duration, ChatMessage, ChatMessagePart, ToolCall};
use super::transcript_store::TranscriptStore;

/// How long a tool call must run before it is drawn (`TOOL_STEP_MIN_MS` in
/// `src/lib/toolActivity.ts`). Most calls are over in a few hundred ms and
/// only flashed a row before the hold existed.
pub const TOOL_STEP_MIN_MS: u64 = 3000;

/// Live state of the session-owned turn, read by the screen each render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnState {
    pub busy: bool,
    /// When the in-flight turn started, for the elapsed counter.
    pub busy_since: Option<u64>,
    /// What the phantom is doing right now: a tool title, or "thinking".
    pub activity: String,
}

impl Default for TurnState {
    fn default() -> Self {
        TurnState {
            busy: false,
            busy_since: None,
            activity: "thinking".to_string(),
        }
    }
}

/// Handle returned by [`TurnStore::subscribe`] that removes the listener again.
pub type ListenerId = u64;

/// The subscribable half of the runner: what the screen needs to DRAW the turn
/// (busy state, elapsed clock, activity label). Same React contract as
/// [`TranscriptStore`]: `get_snapshot` returns the same state until the next
/// mutation, and a mutation notifies every listener once.
pub struct TurnStore {
    state: TurnState,
    listeners: BTreeMap<ListenerId, Box<dyn Fn()>>,
    next_listener: ListenerId,
}

impl Default for TurnStore {
    fn default() -> Self {
        TurnStore::new()
    }
}

impl TurnStore {
    pub fn new() -> Self {
        TurnStore {
            state: TurnState::default(),
            listeners: BTreeMap::new(),
            next_listener: 0,
        }
    }

    pub fn get_snapshot(&self) -> &TurnState {
        &self.state
    }

    /// Subscribe to state changes; returns the id to pass to `unsubscribe`.
    pub fn subscribe(&mut self, listener: impl Fn() + 'static) -> ListenerId {
        let id = self.next_listener;
        self.next_listener += 1;
        self.listeners.insert(id, Box::new(listener));
        id
    }

    pub fn unsubscribe(&mut self, id: ListenerId) {
        self.listeners.remove(&id);
    }

    /// A turn started: busy from `since`, activity reset to "thinking".
    pub fn start(&mut self, since: u64) {
        self.set(TurnState {
            busy: true,
            busy_since: Some(since),
            activity: "thinking".to_string(),
        });
    }

    /// Change the activity label. A no-op (no notification) when unchanged —
    /// `setActivity` runs on every event and a listener wake per identical
    /// string would re-render the frame for nothing.
    pub fn set_activity(&mut self, activity: &str) {
        if self.state.activity == activity {
            return;
        }
        self.set(TurnState {
            busy: self.state.busy,
            busy_since: self.state.busy_since,
            activity: activity.to_string(),
        });
    }

    /// The turn ended, whatever the way: no busy state survives it.
    pub fn idle(&mut self) {
        if !self.state.busy {
            return;
        }
        self.set(TurnState {
            busy: false,
            busy_since: None,
            activity: "thinking".to_string(),
        });
    }

    fn set(&mut self, next: TurnState) {
        self.state = next;
        for listener in self.listeners.values() {
            listener();
        }
    }
}

impl std::fmt::Debug for TurnStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnStore")
            .field("state", &self.state)
            .field("listeners", &self.listeners.len())
            .finish()
    }
}

/// One event from the turn's `send` stream (`ChatEvent` in chatSession.ts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// A slice of assistant text. Append it; do not replace.
    Text(String),
    /// A tool call started. `index` addresses it for the later duration.
    Tool { index: usize, title: String },
    /// The previous tool call finished, `ms` after it started.
    ToolDone { index: usize, ms: u64 },
    /// The harness is alive but has produced nothing yet.
    Thinking,
    /// Narration-decay replay (issue #551): model-written reasoning as
    /// liveness — trimmed to the first line, never a transcript row.
    Reasoning(String),
    /// The authoritative final text of the turn.
    Done(String),
    /// The turn failed.
    Error(String),
}

/// The abort controller the in-flight turn's `send` observes (`AbortSignal`).
///
/// Shared (cloneable) between the runner and the caller streaming the events,
/// so an abort from the TUI key loop reaches the harness worker. The first
/// abort wins; later aborts keep the original reason, as `AbortController` does.
#[derive(Debug, Clone)]
pub struct AbortSignal(Arc<AbortSignalInner>);

#[derive(Debug, Default)]
struct AbortSignalInner {
    aborted: AtomicBool,
    reason: Mutex<Option<String>>,
}

impl Default for AbortSignal {
    fn default() -> Self {
        AbortSignal::new()
    }
}

impl AbortSignal {
    pub fn new() -> Self {
        AbortSignal(Arc::new(AbortSignalInner::default()))
    }

    /// Abort the turn with a recorded reason. Idempotent; the first reason
    /// stands (so a `^c` `"stop"` is not overwritten by a later `"interrupt"`).
    pub fn abort(&self, reason: &str) {
        if self.0.aborted.load(Ordering::Acquire) {
            return;
        }
        let mut slot = match self.0.reason.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.is_none() {
            *slot = Some(reason.to_string());
        }
        self.0.aborted.store(true, Ordering::Release);
    }

    pub fn is_aborted(&self) -> bool {
        self.0.aborted.load(Ordering::Acquire)
    }

    /// `signal.reason` — `None` until aborted.
    pub fn reason(&self) -> Option<String> {
        match self.0.reason.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

/// A turn the caller must now stream: `send(text, signal)` yields events into
/// [`TurnRunner::handle_event`] until the stream ends, then
/// [`TurnRunner::end_turn`].
#[derive(Debug, Clone)]
pub struct TurnStart {
    pub text: String,
    pub signal: AbortSignal,
}

struct PendingTool {
    title: String,
    started_at: u64,
}

#[derive(Clone, Copy)]
struct ShownTool {
    tools_index: usize,
    part_index: usize,
}

struct ActiveTurn {
    signal: AbortSignal,
    slot: usize,
    pending_tools: BTreeMap<usize, PendingTool>,
    shown_tools: BTreeMap<usize, ShownTool>,
}

/// The session's turn primitive: one user message, its events as it streams.
pub struct TurnRunner {
    turn: TurnStore,
    transcript: TranscriptStore,
    tool_min_ms: u64,
    /// The turn in flight, if any.
    active: Option<ActiveTurn>,
    /// A prompt submitted while a turn was running; it starts when that turn
    /// has unwound. Overwritten by a newer submit (the generation counter: a
    /// prompt superseded while it waited is dropped).
    pending: Option<String>,
}

impl TurnRunner {
    /// `createTurnRunner` with the default tool-step hold.
    pub fn new(transcript: TranscriptStore) -> Self {
        TurnRunner::with_tool_min_ms(transcript, TOOL_STEP_MIN_MS)
    }

    /// `createTurnRunner(send, transcript, { toolMinMs })`: the test seam for
    /// the tool hold.
    pub fn with_tool_min_ms(transcript: TranscriptStore, tool_min_ms: u64) -> Self {
        TurnRunner {
            turn: TurnStore::new(),
            transcript,
            tool_min_ms,
            active: None,
            pending: None,
        }
    }

    /// The observable turn state for the view.
    pub fn turn(&self) -> &TurnStore {
        &self.turn
    }

    pub fn turn_mut(&mut self) -> &mut TurnStore {
        &mut self.turn
    }

    pub fn transcript(&self) -> &TranscriptStore {
        &self.transcript
    }

    pub fn transcript_mut(&mut self) -> &mut TranscriptStore {
        &mut self.transcript
    }

    /// The abort controller of the turn in flight (`activeTurn`, what `/stop`
    /// reaches).
    pub fn active_signal(&self) -> Option<&AbortSignal> {
        self.active.as_ref().map(|a| &a.signal)
    }

    fn active_slot(&self) -> Option<usize> {
        self.active.as_ref().map(|a| a.slot)
    }

    /// Submit a prompt.
    ///
    /// When no turn is running this starts the turn at once and returns its
    /// [`TurnStart`]. When a turn IS running this interrupts it (reason
    /// `"interrupt"`, so the turn is marked interrupted and history stays in
    /// the order it was typed) and queues this prompt; `None` is returned and
    /// the queued prompt comes back from [`TurnRunner::end_turn`] once the
    /// interrupted turn has unwound. A second submit before then replaces the
    /// queued prompt (its generation is superseded).
    pub fn submit(&mut self, text: &str, now_ms: u64) -> Option<TurnStart> {
        if let Some(active) = &self.active {
            active.signal.abort("interrupt");
            self.pending = Some(text.to_string());
            return None;
        }
        Some(self.start_turn(text.to_string(), now_ms))
    }

    fn start_turn(&mut self, text: String, now_ms: u64) -> TurnStart {
        let signal = AbortSignal::new();
        self.turn.start(now_ms);
        let time = clock_hhmm(now_ms);
        let slot = self.transcript.get_snapshot().len() + 1;
        self.transcript.append([
            ChatMessage::user(&text, &time),
            ChatMessage::assistant("", &time),
        ]);
        self.active = Some(ActiveTurn {
            signal: signal.clone(),
            slot,
            pending_tools: BTreeMap::new(),
            shown_tools: BTreeMap::new(),
        });
        TurnStart { text, signal }
    }

    /// Abort the turn in flight with a recorded reason (`"stop"` from `^c` /
    /// `/stop`). A no-op when idle.
    pub fn abort_turn(&mut self, reason: &str) {
        if let Some(active) = &self.active {
            active.signal.abort(reason);
        }
    }

    /// Show every held tool call that has now been running for `tool_min_ms`
    /// (the TS `setTimeout` callback). Call from the UI tick; idle when no
    /// turn is running, and a no-op once shown.
    pub fn flush_timers(&mut self, now_ms: u64) {
        let Some(active) = &self.active else {
            return;
        };
        let due: Vec<(usize, String)> = active
            .pending_tools
            .iter()
            .filter(|(_, held)| now_ms.saturating_sub(held.started_at) >= self.tool_min_ms)
            .map(|(index, held)| (*index, held.title.clone()))
            .collect();
        for (index, title) in due {
            self.show_tool(index, &title, None);
        }
    }

    /// Apply one event of the running turn (the TS `for await` loop body).
    /// Returns `false` when no turn is running (a stale event from an
    /// interrupted stream is dropped).
    pub fn handle_event(&mut self, event: ChatEvent, now_ms: u64) -> bool {
        if self.active.is_none() {
            return false;
        }
        match event {
            ChatEvent::Text(text) => {
                self.turn.set_activity("writing the reply");
                if let Some(slot) = self.active_slot() {
                    self.transcript.patch(slot, |mut m| {
                        // Ordered timeline: a text run continues the trailing
                        // text part, or opens a new one after a tool call —
                        // narration keeps its place in the order it happened
                        // instead of pooling above the whole reply.
                        match m.parts.last_mut() {
                            Some(ChatMessagePart::Text { text: trailing }) => {
                                trailing.push_str(&text);
                            }
                            _ => m.parts.push(ChatMessagePart::Text { text: text.clone() }),
                        }
                        m.text.push_str(&text);
                        m
                    });
                }
            }
            ChatEvent::Thinking => self.turn.set_activity("thinking"),
            ChatEvent::Reasoning(text) => {
                // Liveness label only: first line, clipped to 120 chars.
                let first_line = text.split('\n').next().unwrap_or(&text);
                let label: String = if first_line.chars().count() > 120 {
                    let mut clipped: String = first_line.chars().take(120).collect();
                    clipped.push('\u{2026}');
                    clipped
                } else {
                    first_line.to_string()
                };
                self.turn.set_activity(&label);
            }
            ChatEvent::Tool { index, title } => {
                if let Some(active) = &mut self.active {
                    active.pending_tools.insert(
                        index,
                        PendingTool {
                            title,
                            started_at: now_ms,
                        },
                    );
                }
            }
            ChatEvent::ToolDone { index, ms } => self.finish_tool(index, ms),
            ChatEvent::Done(text) => {
                self.settle_held_tools(now_ms);
                if let Some(slot) = self.active_slot() {
                    self.transcript.patch(slot, |mut m| {
                        let parts = m.parts.clone();
                        let streamed: String = parts
                            .iter()
                            .filter_map(|p| match p {
                                ChatMessagePart::Text { text } => Some(text.as_str()),
                                ChatMessagePart::Tool { .. } => None,
                            })
                            .collect();
                        let mut next = parts.clone();
                        if !text.is_empty() && text != streamed {
                            // The terminal `done` carries the authoritative
                            // final text, which can cover only the harness
                            // that actually answered (chain fallback): replace
                            // the trailing text run after the last tool call
                            // and keep the earlier narration. When it matches
                            // what streamed, the timeline already IS the reply.
                            let keep = parts
                                .iter()
                                .rposition(|p| matches!(p, ChatMessagePart::Tool { .. }))
                                .map(|i| i + 1)
                                .unwrap_or(0);
                            next.truncate(keep);
                            next.push(ChatMessagePart::Text { text: text.clone() });
                        }
                        if !text.is_empty() {
                            m.text = text.clone();
                        }
                        m.parts = next;
                        m
                    });
                }
            }
            ChatEvent::Error(message) => {
                if let Some(slot) = self.active_slot() {
                    self.transcript.patch(slot, |mut m| {
                        m.error = Some(message.clone());
                        m
                    });
                }
            }
        }
        true
    }

    /// The turn's event stream ended normally: settle held tools, write the
    /// placeholder when the turn said nothing, go idle, and — if a prompt was
    /// queued behind an interrupt and is still the newest — start it and hand
    /// it back for streaming.
    pub fn end_turn(&mut self, now_ms: u64) -> Option<TurnStart> {
        self.finish_turn(now_ms, true)
    }

    /// The turn's event stream failed (the TS `send` throwing): the `finally`
    /// half runs without the placeholder patch, then any queued prompt starts.
    pub fn fail_turn(&mut self, now_ms: u64) -> Option<TurnStart> {
        self.finish_turn(now_ms, false)
    }

    fn finish_turn(&mut self, now_ms: u64, placeholder: bool) -> Option<TurnStart> {
        if placeholder {
            // A finished turn that said nothing and reported nothing must
            // still SAY so. A stopped or superseded turn says THAT, not "(no
            // reply)": nothing failed to answer, the user ended it.
            let text = match self.active.as_ref() {
                Some(a) if a.signal.is_aborted() => "(interrupted)",
                _ => "(no reply)",
            };
            if let Some(slot) = self.active_slot() {
                self.transcript.patch(slot, |mut m| {
                    if m.text.is_empty() && m.error.is_none() {
                        m.text = text.to_string();
                        // The placeholder rides the timeline too, so a turn
                        // that called tools but said nothing still shows it
                        // under them.
                        m.parts.push(ChatMessagePart::Text {
                            text: text.to_string(),
                        });
                    }
                    m
                });
            }
        }
        self.settle_held_tools(now_ms);
        self.turn.idle();
        self.active = None;
        let pending = self.pending.take();
        pending.map(|text| self.start_turn(text, now_ms))
    }

    /// Draw a tool step now (it has run long enough) and remember where it
    /// landed so its duration can be filled in when it finishes.
    fn show_tool(&mut self, index: usize, title: &str, duration_ms: Option<u64>) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        active.pending_tools.remove(&index);
        if !active.shown_tools.contains_key(&index) {
            let first_line = title.split('\n').next().unwrap_or("");
            let activity = if first_line.is_empty() {
                "working"
            } else {
                first_line
            };
            self.turn.set_activity(activity);
            let mut tools_index = 0usize;
            let mut part_index = 0usize;
            self.transcript.patch(active.slot, |mut m| {
                m.tools.push(ToolCall {
                    title: title.to_string(),
                    duration: format_duration(duration_ms),
                });
                tools_index = m.tools.len() - 1;
                m.parts.push(ChatMessagePart::Tool {
                    title: title.to_string(),
                    duration_ms,
                });
                part_index = m.parts.len() - 1;
                m
            });
            active.shown_tools.insert(
                index,
                ShownTool {
                    tools_index,
                    part_index,
                },
            );
        }
        self.active = Some(active);
    }

    /// A tool step ended: draw it if it ran long enough, else drop it; and
    /// fill its duration in when it was already drawn.
    fn finish_tool(&mut self, index: usize, ms: u64) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        let held = active.pending_tools.remove(&index);
        let shown = active.shown_tools.get(&index).copied();
        let slot = active.slot;
        self.active = Some(active);
        if let Some(held) = held {
            if ms >= self.tool_min_ms {
                self.show_tool(index, &held.title, Some(ms));
            }
            return;
        }
        let Some(at) = shown else {
            return;
        };
        self.transcript.patch(slot, |mut m| {
            if let Some(tool) = m.tools.get_mut(at.tools_index) {
                tool.duration = format_duration(Some(ms));
            }
            if let Some(ChatMessagePart::Tool { duration_ms, .. }) = m.parts.get_mut(at.part_index)
            {
                *duration_ms = Some(ms);
            }
            m
        });
    }

    /// The turn is over: draw anything still held that ran long enough.
    fn settle_held_tools(&mut self, now_ms: u64) {
        let Some(active) = &mut self.active else {
            return;
        };
        let pending = std::mem::take(&mut active.pending_tools);
        for (index, held) in pending {
            let ms = now_ms.saturating_sub(held.started_at);
            if ms >= self.tool_min_ms {
                self.show_tool(index, &held.title, Some(ms));
            }
        }
    }
}

impl std::fmt::Debug for TurnRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnRunner")
            .field("turn", &self.turn)
            .field("messages", &self.transcript.get_snapshot().len())
            .field("active", &self.active.is_some())
            .field("pending", &self.pending.is_some())
            .finish()
    }
}

/// `HH:MM` in local time for a transcript header (`new Date(at)` → `HH:MM`).
#[cfg(unix)]
fn clock_hhmm(now_ms: u64) -> String {
    let t = (now_ms / 1000) as libc::time_t;
    // SAFETY: localtime_r writes only into the tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

#[cfg(not(unix))]
fn clock_hhmm(now_ms: u64) -> String {
    // No local-time call without libc: UTC is still a true clock reading.
    let minutes = (now_ms / 60_000) % 1440;
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn runner() -> TurnRunner {
        TurnRunner::with_tool_min_ms(TranscriptStore::new(Vec::new()), 1000)
    }

    fn assistant_slot(runner: &TurnRunner) -> &ChatMessage {
        let messages = runner.transcript().get_snapshot();
        messages.last().expect("assistant slot")
    }

    #[test]
    fn submit_starts_a_turn_and_marks_busy() {
        let mut r = runner();
        let start = r.submit("hello", 1000).expect("starts immediately");
        assert_eq!(start.text, "hello");
        assert!(!start.signal.is_aborted());
        assert!(r.turn().get_snapshot().busy);
        assert_eq!(r.turn().get_snapshot().busy_since, Some(1000));
        assert_eq!(r.turn().get_snapshot().activity, "thinking");
        let messages = r.transcript().get_snapshot();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, super::super::chat::Role::User);
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[1].role, super::super::chat::Role::Assistant);
        assert_eq!(messages[1].text, "");
    }

    #[test]
    fn a_submit_during_a_running_turn_interrupts_it_and_runs_after() {
        let mut r = runner();
        let first = r.submit("first question", 1000).expect("starts");
        assert!(r.submit("second question", 1100).is_none());
        assert!(first.signal.is_aborted());
        assert_eq!(first.signal.reason().as_deref(), Some("interrupt"));

        // The interrupted turn ends: placeholder, then the queued prompt starts.
        let second = r.end_turn(1200).expect("queued prompt starts");
        assert_eq!(second.text, "second question");
        assert!(r.turn().get_snapshot().busy);
        assert_eq!(r.turn().get_snapshot().busy_since, Some(1200));

        let texts: Vec<(String, String)> = r
            .transcript()
            .get_snapshot()
            .iter()
            .map(|m| (format!("{:?}", m.role), m.text.clone()))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("User".to_string(), "first question".to_string()),
                ("Assistant".to_string(), "(interrupted)".to_string()),
                ("User".to_string(), "second question".to_string()),
                ("Assistant".to_string(), "".to_string()),
            ]
        );
    }

    #[test]
    fn a_second_submit_while_interrupted_replaces_the_queued_prompt() {
        let mut r = runner();
        let first = r.submit("first", 1000).expect("starts");
        assert!(r.submit("second", 1100).is_none());
        assert!(r.submit("third", 1150).is_none());
        assert_eq!(first.signal.reason().as_deref(), Some("interrupt"));

        let started = r.end_turn(1200).expect("newest queued prompt starts");
        assert_eq!(started.text, "third");
        let user_texts: Vec<&str> = r
            .transcript()
            .get_snapshot()
            .iter()
            .filter(|m| m.role == super::super::chat::Role::User)
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(user_texts, vec!["first", "third"]);
    }

    #[test]
    fn abort_turn_records_the_reason_and_end_turn_goes_idle() {
        let mut r = runner();
        let start = r.submit("long running", 1000).expect("starts");
        r.abort_turn("stop");
        assert!(start.signal.is_aborted());
        assert_eq!(start.signal.reason().as_deref(), Some("stop"));
        // A later abort never overwrites the first reason.
        r.abort_turn("interrupt");
        assert_eq!(start.signal.reason().as_deref(), Some("stop"));

        assert!(r.end_turn(1500).is_none());
        assert!(!r.turn().get_snapshot().busy);
        assert_eq!(r.turn().get_snapshot().busy_since, None);
        assert_eq!(r.turn().get_snapshot().activity, "thinking");
        assert_eq!(assistant_slot(&r).text, "(interrupted)");
    }

    #[test]
    fn an_empty_finished_turn_gets_the_no_reply_placeholder() {
        let mut r = runner();
        r.submit("hello", 1000);
        r.end_turn(1100);
        let m = assistant_slot(&r);
        assert_eq!(m.text, "(no reply)");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Text {
                text: "(no reply)".to_string()
            }]
        );
    }

    #[test]
    fn a_text_run_streams_into_the_assistant_slot_in_order() {
        let mut r = runner();
        r.submit("hi", 1000);
        assert!(r.handle_event(ChatEvent::Text("working ".into()), 1000));
        assert_eq!(r.turn().get_snapshot().activity, "writing the reply");
        assert!(r.handle_event(ChatEvent::Text("on it".into()), 1001));

        let m = assistant_slot(&r);
        assert_eq!(m.text, "working on it");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Text {
                text: "working on it".to_string()
            }]
        );
    }

    #[test]
    fn thinking_and_reasoning_drive_the_activity_label() {
        let mut r = runner();
        r.submit("hi", 1000);
        r.handle_event(ChatEvent::Thinking, 1000);
        assert_eq!(r.turn().get_snapshot().activity, "thinking");

        r.handle_event(
            ChatEvent::Reasoning("checking the file\nsecond line".into()),
            1001,
        );
        assert_eq!(r.turn().get_snapshot().activity, "checking the file");

        let long = "x".repeat(130);
        r.handle_event(ChatEvent::Reasoning(long), 1002);
        let activity = r.turn().get_snapshot().activity.clone();
        assert_eq!(activity.chars().count(), 121);
        assert!(activity.ends_with('\u{2026}'));
        assert_eq!(
            activity.chars().take(120).collect::<String>(),
            "x".repeat(120)
        );
    }

    #[test]
    fn a_fast_tool_never_draws_and_a_slow_one_carries_its_duration() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(
            ChatEvent::Tool {
                index: 0,
                title: "Read: src/app.ts".into(),
            },
            1000,
        );
        // It finished in 200ms — below the 1000ms hold: dropped.
        r.handle_event(ChatEvent::ToolDone { index: 0, ms: 200 }, 1200);
        assert!(assistant_slot(&r).tools.is_empty());
        assert!(assistant_slot(&r).parts.is_empty());

        r.handle_event(
            ChatEvent::Tool {
                index: 1,
                title: "Read: src/other.ts".into(),
            },
            2000,
        );
        r.handle_event(ChatEvent::ToolDone { index: 1, ms: 4000 }, 6000);
        let m = assistant_slot(&r);
        assert_eq!(m.tools.len(), 1);
        assert_eq!(m.tools[0].title, "Read: src/other.ts");
        assert_eq!(m.tools[0].duration, "4s");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Tool {
                title: "Read: src/other.ts".to_string(),
                duration_ms: Some(4000),
            }]
        );
        // The activity line took the tool title while it was drawn.
        assert_eq!(r.turn().get_snapshot().activity, "Read: src/other.ts");
    }

    #[test]
    fn a_held_tool_is_drawn_only_when_the_timer_fires() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(
            ChatEvent::Tool {
                index: 0,
                title: "Bash".into(),
            },
            1000,
        );
        r.flush_timers(1999);
        assert!(assistant_slot(&r).tools.is_empty());
        assert_eq!(r.turn().get_snapshot().activity, "thinking");

        r.flush_timers(2000);
        let m = assistant_slot(&r);
        assert_eq!(m.tools.len(), 1);
        assert_eq!(m.tools[0].duration, "\u{2026}");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Tool {
                title: "Bash".to_string(),
                duration_ms: None,
            }]
        );
        assert_eq!(r.turn().get_snapshot().activity, "Bash");

        // Once shown, a later timer tick never duplicates the row.
        r.flush_timers(2500);
        assert_eq!(assistant_slot(&r).tools.len(), 1);

        // Its finish fills the duration in.
        r.handle_event(ChatEvent::ToolDone { index: 0, ms: 1500 }, 2500);
        let m = assistant_slot(&r);
        assert_eq!(m.tools[0].duration, "2s");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Tool {
                title: "Bash".to_string(),
                duration_ms: Some(1500),
            }]
        );
    }

    #[test]
    fn held_tools_that_ran_long_are_settled_when_the_turn_ends() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(
            ChatEvent::Tool {
                index: 0,
                title: "Bash".into(),
            },
            1000,
        );
        r.end_turn(2500);
        let m = assistant_slot(&r);
        assert_eq!(m.tools.len(), 1);
        assert_eq!(
            m.parts.iter().find_map(|p| match p {
                ChatMessagePart::Tool { duration_ms, .. } => Some(*duration_ms),
                _ => None,
            }),
            Some(Some(1500))
        );
    }

    #[test]
    fn a_text_run_after_a_tool_opens_a_new_part() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(ChatEvent::Text("Working".into()), 1000);
        r.handle_event(
            ChatEvent::Tool {
                index: 0,
                title: "Read: a.ts".into(),
            },
            1000,
        );
        r.handle_event(ChatEvent::ToolDone { index: 0, ms: 1500 }, 2500);
        r.handle_event(ChatEvent::Text(" Done".into()), 2500);
        let m = assistant_slot(&r);
        assert_eq!(m.text, "Working Done");
        assert_eq!(
            m.parts,
            vec![
                ChatMessagePart::Text {
                    text: "Working".to_string()
                },
                ChatMessagePart::Tool {
                    title: "Read: a.ts".to_string(),
                    duration_ms: Some(1500),
                },
                ChatMessagePart::Text {
                    text: " Done".to_string()
                },
            ]
        );
    }

    #[test]
    fn done_replaces_diverged_trailing_text_after_the_last_tool() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(ChatEvent::Text("I'll check".into()), 1000);
        r.handle_event(
            ChatEvent::Tool {
                index: 0,
                title: "Read: a.ts".into(),
            },
            1000,
        );
        r.handle_event(ChatEvent::ToolDone { index: 0, ms: 1500 }, 2500);
        r.handle_event(ChatEvent::Text("partial".into()), 2500);
        r.handle_event(ChatEvent::Done("final answer".into()), 2600);
        let m = assistant_slot(&r);
        assert_eq!(m.text, "final answer");
        assert_eq!(
            m.parts,
            vec![
                ChatMessagePart::Text {
                    text: "I'll check".to_string()
                },
                ChatMessagePart::Tool {
                    title: "Read: a.ts".to_string(),
                    duration_ms: Some(1500),
                },
                ChatMessagePart::Text {
                    text: "final answer".to_string()
                },
            ]
        );
    }

    #[test]
    fn done_matching_the_streamed_text_keeps_the_timeline() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(ChatEvent::Text("done it".into()), 1000);
        r.handle_event(ChatEvent::Done("done it".into()), 1100);
        let m = assistant_slot(&r);
        assert_eq!(m.text, "done it");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Text {
                text: "done it".to_string()
            }]
        );
    }

    #[test]
    fn done_with_no_streamed_text_still_sets_the_reply() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(ChatEvent::Done("final".into()), 1100);
        let m = assistant_slot(&r);
        assert_eq!(m.text, "final");
        assert_eq!(
            m.parts,
            vec![ChatMessagePart::Text {
                text: "final".to_string()
            }]
        );
    }

    #[test]
    fn an_error_event_blocks_the_placeholder() {
        let mut r = runner();
        r.submit("go", 1000);
        r.handle_event(ChatEvent::Error("boom".into()), 1100);
        r.end_turn(1200);
        let m = assistant_slot(&r);
        assert_eq!(m.error.as_deref(), Some("boom"));
        assert_eq!(m.text, "");
        assert!(m.parts.is_empty());
    }

    #[test]
    fn a_failed_turn_idles_without_a_placeholder_and_starts_the_queue() {
        let mut r = runner();
        r.submit("first", 1000);
        r.submit("second", 1100);
        let next = r.fail_turn(1200).expect("queued prompt starts");
        assert_eq!(next.text, "second");
        let first_reply = &r.transcript().get_snapshot()[1];
        assert_eq!(first_reply.text, "");
        assert!(first_reply.error.is_none());
    }

    #[test]
    fn stale_events_after_the_turn_ended_are_dropped() {
        let mut r = runner();
        r.submit("go", 1000);
        r.end_turn(1100);
        assert!(!r.handle_event(ChatEvent::Text("late".into()), 1200));
        assert_eq!(assistant_slot(&r).text, "(no reply)");
    }

    #[test]
    fn a_patch_after_a_session_reset_is_a_no_op() {
        let mut r = runner();
        r.submit("go", 1000);
        r.transcript_mut().reset(Vec::new());
        assert!(r.handle_event(ChatEvent::Text("partial".into()), 1001));
        assert!(r.transcript().get_snapshot().is_empty());
        // The turn still ends cleanly.
        r.end_turn(1100);
        assert!(!r.turn().get_snapshot().busy);
    }

    #[test]
    fn turn_store_notifies_only_on_change() {
        let mut store = TurnStore::new();
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        let id = store.subscribe(move || *seen.borrow_mut() += 1);

        assert!(!store.get_snapshot().busy);
        assert_eq!(store.get_snapshot().activity, "thinking");
        assert_eq!(store.get_snapshot().busy_since, None);

        store.start(500);
        assert_eq!(*calls.borrow(), 1);
        store.set_activity("thinking"); // unchanged: no notification
        assert_eq!(*calls.borrow(), 1);
        store.set_activity("writing the reply");
        assert_eq!(*calls.borrow(), 2);
        store.idle();
        assert_eq!(*calls.borrow(), 3);
        assert_eq!(store.get_snapshot().busy_since, None);
        store.idle(); // already idle: no notification
        assert_eq!(*calls.borrow(), 3);

        store.unsubscribe(id);
        store.start(600);
        assert_eq!(*calls.borrow(), 3);
    }
}

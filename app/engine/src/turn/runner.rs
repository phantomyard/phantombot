//! The shared "run the subprocess and pump its JSONL stdout" engine
//! (src/lib/harnessRunner.ts: runHarnessProcess, drainStderr, isShutdownExit,
//! HarnessProcessSpec).
//!
//! The caller spawns the process (it owns the CLI-specific args/env/stdin
//! mode) and hands it in as a [`HarnessProcess`]. Every harness used to
//! reimplement this same body; now it lives here once and harnesses supply
//! only the variable points via [`HarnessProcessSpec`].
//!
//! The chunk stream is produced by a worker thread and handed out through a
//! channel, so the returned iterator is blocking and the replay deadline can
//! be raced against the stdout read with `recv_timeout`.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::log;
use crate::turn::alert::{
    classify_failure, parse_retry_after_ms, parse_retry_deadline_ms, HarnessFailureCause,
};
use crate::turn::harness::{
    ChunkStream, HarnessChunk, HarnessError, HarnessRequest, ParseEventResult,
};
use crate::turn::killer::{
    default_tool_timeout_ms, kill_cause_to_error_chunk, HarnessActivity, KillCoordinator,
    KillCoordinatorOpts, KillTarget, DEFAULT_THINKING_TIMEOUT_MS,
};
use crate::turn::replay::{
    now_ms, replay_chunk, ReasoningReplay, ReasoningReplayConfig, VisibleKind,
};

/// How a subprocess ended: exit code plus the signal name when killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: i32,
    pub signal: Option<String>,
}

/// The spawned child, as the runner sees it: a kill target plus its three
/// pipes and the exit wait. Implementations wrap a real child (or a scripted
/// fake in tests).
pub trait HarnessProcess: KillTarget {
    /// Write to stdin. May fail with EPIPE when the child already died.
    fn write_stdin(&self, data: &[u8]) -> io::Result<()>;
    /// Close stdin (the child sees EOF).
    fn close_stdin(&self);
    /// Blocking read; returns 0 at EOF.
    fn read_stdout(&self, buf: &mut [u8]) -> io::Result<usize>;
    /// Blocking read; returns 0 at EOF.
    fn read_stderr(&self, buf: &mut [u8]) -> io::Result<usize>;
    /// Wait for the process to exit and return its code/signal.
    fn wait(&self) -> ExitInfo;
}

/// `ToolBoundary` (toolNote.ts): a parser-native tool lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBoundary {
    pub start: bool,
    pub id: String,
}

/// `Partial<ReasoningReplayConfig>`: the overrides a harness supplies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReasoningReplayOverrides {
    pub quiet_window_ms: Option<u64>,
    pub min_interval_ms: Option<u64>,
    pub fallback_fresh_ms: Option<u64>,
    pub max_emit_chars: Option<usize>,
}

impl ReasoningReplayOverrides {
    pub fn resolve(self) -> ReasoningReplayConfig {
        let d = crate::turn::replay::DEFAULT_REASONING_REPLAY;
        ReasoningReplayConfig {
            quiet_window_ms: self.quiet_window_ms.unwrap_or(d.quiet_window_ms),
            min_interval_ms: self.min_interval_ms.unwrap_or(d.min_interval_ms),
            fallback_fresh_ms: self.fallback_fresh_ms.unwrap_or(d.fallback_fresh_ms),
            max_emit_chars: self.max_emit_chars.unwrap_or(d.max_emit_chars),
        }
    }
}

type ParseEventFn = Box<dyn Fn(&Value) -> ParseEventResult + Send + Sync>;
type ToolBoundaryFn = Box<dyn Fn(&Value) -> Vec<ToolBoundary> + Send + Sync>;
type ActivityFn = Box<dyn Fn(&Value, &HarnessChunk) -> HarnessActivity + Send + Sync>;
type DoneMetaFn =
    Box<dyn Fn(&str, Option<&Map<String, Value>>) -> Map<String, Value> + Send + Sync>;
type LineFn = Box<dyn Fn(&str) + Send + Sync>;
type EarlyErrorFn = Box<dyn Fn() -> Option<HarnessError> + Send + Sync>;

/// `HarnessProcessSpec`.
pub struct HarnessProcessSpec {
    /// The already-spawned subprocess.
    pub proc: Arc<dyn HarnessProcess>,
    /// The originating request (timeouts, signal, harnessId labelling).
    pub req: HarnessRequest,
    /// Stable harness id, e.g. "claude".
    pub harness_id: String,
    /// Payload to write to stdin then close. None for argv-only harnesses.
    pub stdin_payload: Option<String>,
    /// Translate one parsed stdout line into a chunk, a reasoning capture, or
    /// nothing.
    pub parse_event: ParseEventFn,
    /// Identify parser-native tool lifecycle events without changing chunks.
    pub tool_boundary: Option<ToolBoundaryFn>,
    /// Narration-decay replay config. None disables replay.
    pub reasoning_replay: Option<ReasoningReplayOverrides>,
    /// Classify a chunk for the idle timer.
    pub activity: ActivityFn,
    /// Build the terminal `done` chunk's meta.
    pub build_done_meta: DoneMetaFn,
    /// Cap for a non-JSON progress note. None = the full line.
    pub progress_note_limit: Option<usize>,
    /// Side-effect for each non-JSON stdout line.
    pub on_non_json_line: Option<LineFn>,
    /// Per-line stderr handler. Defaults to a debug log tagged with harnessId.
    pub on_stderr_line: Option<LineFn>,
    /// Parse the decoder tail after stdout closes.
    pub flush_tail: bool,
    /// Require an explicit completion signal before exit 0 means done.
    pub require_completion: bool,
    /// Wall-clock cap (ms) on one parser-identified in-flight tool.
    pub tool_timeout_ms: Option<u64>,
    /// Terminal error with priority over kill-cause / exit-code.
    pub early_error: Option<EarlyErrorFn>,
}

/// Stderr ring: 20 lines of 500 UTF-16 units each.
const STDERR_RING_SIZE: usize = 20;
const STDERR_LINE_MAX: usize = 500;

/// Bounded ring of redacted stderr lines (20 lines of 500 UTF-16 units).
#[derive(Clone)]
struct StderrRing {
    lines: Arc<Mutex<VecDeque<String>>>,
}

impl StderrRing {
    fn new() -> Self {
        Self {
            lines: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn push(&self, line: &str) {
        let redacted = log::redact(line);
        let capped = utf16_prefix(&redacted, STDERR_LINE_MAX);
        let mut ring = self.lines.lock().unwrap();
        ring.push_back(capped);
        if ring.len() > STDERR_RING_SIZE {
            ring.pop_front();
        }
    }

    fn snapshot(&self) -> Vec<String> {
        self.lines.lock().unwrap().iter().cloned().collect()
    }
}

fn utf16_prefix(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in s.chars() {
        let w = ch.len_utf16();
        if units + w > max_units {
            break;
        }
        units += w;
        out.push(ch);
    }
    out
}

/// `drainStderr`: read stderr line-by-line, invoking `on_line` for every
/// non-empty trimmed line. Swallows read errors.
pub fn drain_stderr(
    proc: Arc<dyn HarnessProcess>,
    on_line: impl Fn(&str),
    max_pending_bytes: usize,
) {
    let mut buf: Vec<u8> = Vec::new();
    let mut discarding_oversized = false;
    let mut chunk = [0u8; 8192];
    let emit = |line: &str, on_line: &dyn Fn(&str)| {
        let trimmed = crate::js::trim(line);
        if !trimmed.is_empty() {
            on_line(trimmed);
        }
    };
    loop {
        let n = match proc.read_stderr(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        if discarding_oversized {
            // Still inside the oversized line — swallow until its newline.
            let nl = buf.iter().position(|b| *b == b'\n');
            match nl {
                None => {
                    buf.clear();
                    continue;
                }
                Some(pos) => {
                    buf.drain(..=pos);
                    discarding_oversized = false;
                }
            }
        }
        // Emit complete lines first, then judge the trailing partial against
        // the cap, so a line is either emitted whole or replaced by the
        // marker — never sliced at the cap boundary (PR #464).
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            emit(&text, &on_line);
        }
        if buf.len() >= max_pending_bytes {
            let marker = format!("[stderr line truncated: exceeded {max_pending_bytes} bytes]");
            emit(&marker, &on_line);
            buf.clear();
            discarding_oversized = true;
        }
    }
    if !discarding_oversized {
        let text = String::from_utf8_lossy(&buf).into_owned();
        emit(&text, &on_line);
    }
}

/// `isShutdownExit`: did the host ask everything to stop?
pub fn is_shutdown_exit(signal_code: Option<&str>, code: i32) -> bool {
    if matches!(signal_code, Some("SIGTERM" | "SIGINT" | "SIGHUP")) {
        return true;
    }
    matches!(code, 143 | 130 | 129)
}

enum Out {
    Data(Vec<u8>),
    Eof,
}

struct TurnState {
    killer: Arc<KillCoordinator>,
    replay: Option<ReasoningReplay>,
    final_text: String,
    captured: Option<Map<String, Value>>,
    saw_completion: bool,
    saw_error_chunk: bool,
    saw_tool: bool,
    text_after_last_tool: bool,
    terminal_error: Option<HarnessChunk>,
    tx: Sender<HarnessChunk>,
    gone: bool,
}

impl TurnState {
    fn send(&mut self, chunk: HarnessChunk) {
        if self.tx.send(chunk).is_err() {
            self.gone = true;
        }
    }

    fn consume(&mut self, spec: &HarnessProcessSpec, parsed: &Value) {
        if let Some(tool_boundary) = &spec.tool_boundary {
            for boundary in tool_boundary(parsed) {
                if boundary.start {
                    self.killer.tool_start(&boundary.id);
                } else {
                    self.killer.tool_end(&boundary.id);
                }
                // Any tool boundary invalidates earlier text as the final
                // reply: a completed turn must produce text AFTER its last
                // tool boundary (issue #598).
                self.saw_tool = true;
                self.text_after_last_tool = false;
            }
        }
        let res = (spec.parse_event)(parsed);
        let c = match res {
            ParseEventResult::None => return,
            ParseEventResult::Chunk(c) => c,
            ParseEventResult::Capture(cap) => match self.replay.as_mut() {
                Some(replay) => match replay.capture(cap) {
                    Some(c) => c,
                    None => return,
                },
                None => match cap.chunk {
                    Some(c) => c,
                    None => return,
                },
            },
        };
        if matches!(c, HarnessChunk::Error(_)) {
            self.saw_error_chunk = true;
        }
        if let HarnessChunk::Error(err) = &c {
            if err.terminal {
                // Policy tripwire: yield this one chunk, kill the process NOW,
                // and drop everything it says after.
                self.terminal_error = Some(c.clone());
                self.killer.terminate();
                self.send(c);
                return;
            }
        }
        self.killer.touch((spec.activity)(parsed, &c));
        match &c {
            HarnessChunk::Text(text) => {
                if let Some(replay) = self.replay.as_mut() {
                    replay.visible(VisibleKind::Text, Some(text));
                }
            }
            HarnessChunk::Progress { note, .. } => {
                if let Some(replay) = self.replay.as_mut() {
                    replay.visible(VisibleKind::Progress, Some(note));
                }
            }
            _ => {}
        }
        if let HarnessChunk::Text(text) = &c {
            self.final_text.push_str(text);
            self.text_after_last_tool = true;
        }
        if let HarnessChunk::Done { meta, .. } = c {
            self.captured = Some(meta);
            self.saw_completion = true;
            return;
        }
        self.send(c);
    }

    fn process_line(&mut self, spec: &HarnessProcessSpec, line: &[u8]) {
        let text = String::from_utf8_lossy(line).into_owned();
        let trimmed = crate::js::trim(&text);
        if trimmed.is_empty() {
            return;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                if let Some(on_non_json) = &spec.on_non_json_line {
                    on_non_json(trimmed);
                }
                self.killer.touch(HarnessActivity::Productive);
                let note = match spec.progress_note_limit {
                    Some(limit) => utf16_prefix(trimmed, limit),
                    None => trimmed.to_string(),
                };
                if let Some(replay) = self.replay.as_mut() {
                    replay.visible(VisibleKind::Progress, Some(&note));
                }
                self.send(HarnessChunk::Progress { note, tool: None });
                return;
            }
        };
        self.consume(spec, &parsed);
    }
}

struct ChannelIter {
    rx: Receiver<HarnessChunk>,
}

impl Iterator for ChannelIter {
    type Item = HarnessChunk;
    fn next(&mut self) -> Option<HarnessChunk> {
        self.rx.recv().ok()
    }
}

/// `runHarnessProcess`: run the subprocess and pump its JSONL stdout into a
/// chunk stream. `done`/`error` are always synthesized here; a parser that
/// returns a `done` chunk mid-stream only contributes its meta.
pub fn run_harness_process(spec: HarnessProcessSpec) -> ChunkStream {
    let (tx, rx) = mpsc::channel::<HarnessChunk>();
    thread::spawn(crate::engine_scope::inherit_scope(move || {
        run_worker(spec, tx)
    }));
    Box::new(ChannelIter { rx })
}

fn run_worker(mut spec: HarnessProcessSpec, tx: Sender<HarnessChunk>) {
    let proc = Arc::clone(&spec.proc);
    let harness_id = spec.harness_id.clone();

    // IMPORTANT: the kill coordinator is armed BEFORE any potentially blocking
    // I/O (stdin write), so a hung child that never reads stdin still dies on
    // the hard timeout and the blocked write fails with EPIPE.
    let configured_tool_timeout_ms = spec
        .req
        .tool_timeout_ms
        .or(spec.tool_timeout_ms)
        .unwrap_or_else(|| {
            default_tool_timeout_ms(spec.req.idle_timeout_ms, spec.req.hard_timeout_ms)
        });
    let tool_timeout_ms = match spec.req.hard_timeout_ms {
        Some(hard) => configured_tool_timeout_ms.min(hard),
        None => configured_tool_timeout_ms,
    };
    let killer = Arc::new(KillCoordinator::new(KillCoordinatorOpts {
        target: Arc::clone(&proc) as Arc<dyn KillTarget>,
        idle_timeout_ms: spec.req.idle_timeout_ms,
        hard_timeout_ms: spec.req.hard_timeout_ms,
        soft_timeout_ms: spec.req.soft_timeout_ms,
        startup_timeout_ms: spec.req.startup_timeout_ms,
        tool_timeout_ms: Some(tool_timeout_ms),
        thinking_timeout_ms: Some(
            spec.req
                .thinking_timeout_ms
                .unwrap_or(DEFAULT_THINKING_TIMEOUT_MS),
        ),
        signal: spec.req.signal.clone(),
        harness_id: harness_id.clone(),
        grace_ms: None,
    }));

    // Write stdin then close. EPIPE-tolerant.
    if let Some(payload) = &spec.stdin_payload {
        if let Err(e) = proc.write_stdin(payload.as_bytes()) {
            log::warn(
                &format!("{harness_id}.invoke stdin write failed"),
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
        proc.close_stdin();
    }

    // stderr drain thread: ring buffer plus per-line handler.
    let ring = StderrRing::new();
    let (stderr_done_tx, stderr_done_rx) = mpsc::channel::<()>();
    {
        let proc = Arc::clone(&proc);
        let ring = ring.clone();
        let harness_id = harness_id.clone();
        let on_stderr_line = spec
            .on_stderr_line
            .take()
            .map(|f| Arc::new(f) as Arc<dyn Fn(&str) + Send + Sync>);
        thread::spawn(crate::engine_scope::inherit_scope(move || {
            match on_stderr_line {
                Some(cb) => drain_stderr(
                    proc,
                    |line| {
                        ring.push(line);
                        cb(line);
                    },
                    1_000_000,
                ),
                None => drain_stderr(
                    proc,
                    |line| {
                        ring.push(line);
                        log::debug(
                            &format!("{harness_id} stderr"),
                            &[(
                                "text",
                                serde_json::json!(utf16_prefix(line, STDERR_LINE_MAX)),
                            )],
                        );
                    },
                    1_000_000,
                ),
            }
            let _ = stderr_done_tx.send(());
        }));
    }
    let await_stderr_drained = || {
        // Bounded wait: a stray grandchild holding the stderr fd must not hang
        // the error path.
        let _ = stderr_done_rx.recv_timeout(Duration::from_millis(2_000));
    };

    // stdout pump thread: channel of raw chunks so the loop can race replay
    // deadlines with recv_timeout.
    let (out_tx, out_rx) = mpsc::channel::<Out>();
    {
        let proc = Arc::clone(&proc);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match proc.read_stdout(&mut chunk) {
                    Ok(0) | Err(_) => {
                        let _ = out_tx.send(Out::Eof);
                        break;
                    }
                    Ok(n) => {
                        if out_tx.send(Out::Data(chunk[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    let replay = spec
        .reasoning_replay
        .map(|overrides| ReasoningReplay::new(Some(overrides.resolve()), None));
    let mut state = TurnState {
        killer: Arc::clone(&killer),
        replay,
        final_text: String::new(),
        captured: None,
        saw_completion: false,
        saw_error_chunk: false,
        saw_tool: false,
        text_after_last_tool: false,
        terminal_error: None,
        tx,
        gone: false,
    };

    let mut buffer: Vec<u8> = Vec::new();
    let mut stream_finished = false;

    'outer: loop {
        // Race the next stdout chunk against the replay deadline. When no
        // replay is configured (or nothing can ever emit), just await the
        // read on the legacy path.
        let due_in = state.replay.as_ref().and_then(|r| r.due_in());
        let event = match due_in {
            Some(due) => {
                let wait = Duration::from_millis(due.max(0) as u64);
                match out_rx.recv_timeout(wait) {
                    Ok(ev) => ev,
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(text) = state.replay.as_mut().and_then(|r| r.due()) {
                            state.send(replay_chunk(&text));
                            if state.gone {
                                break 'outer;
                            }
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => Out::Eof,
                }
            }
            None => match out_rx.recv() {
                Ok(ev) => ev,
                Err(_) => Out::Eof,
            },
        };
        match event {
            Out::Eof => {
                stream_finished = true;
                break 'outer;
            }
            Out::Data(bytes) => {
                // First stdout byte means the child is alive — cancel the
                // startup timer. Deliberately NOT touch(): the idle timer
                // measures time since last *productive* output (#123).
                state.killer.first_output();
                buffer.extend_from_slice(&bytes);
                while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=pos).collect();
                    state.process_line(&spec, &line[..line.len() - 1]);
                    if state.terminal_error.is_some() || state.gone {
                        break 'outer;
                    }
                }
            }
        }
    }

    if spec.flush_tail && state.terminal_error.is_none() && !state.gone {
        let tail = String::from_utf8_lossy(&buffer).into_owned();
        let tail = crate::js::trim(&tail).to_string();
        if !tail.is_empty() {
            if let Ok(parsed) = serde_json::from_str::<Value>(&tail) {
                state.consume(&spec, &parsed);
            }
        }
    }

    // finally: an unread stream means the consumer stopped early — the
    // subprocess must die with the stream, and the fallback harness must not
    // start until the abandoned group is gone.
    if !stream_finished && state.terminal_error.is_none() {
        killer.abandon();
    }
    killer.dispose();

    // A terminal policy error wins over everything (its chunk was already
    // sent mid-loop).
    if state.terminal_error.is_some() {
        proc.wait();
        return;
    }

    if let Some(early_error) = &spec.early_error {
        if let Some(err) = early_error() {
            proc.wait();
            state.send(HarnessChunk::Error(err));
            return;
        }
    }

    if let Some(mut err) = kill_cause_to_error_chunk(
        killer.kill_cause(),
        &harness_id,
        spec.req.hard_timeout_ms,
        spec.req.idle_timeout_ms,
        spec.req.startup_timeout_ms,
        killer.tool_was_in_flight_at_kill(),
        spec.req.soft_timeout_ms,
    ) {
        await_stderr_drained();
        err.stderr_tail = ring.snapshot();
        state.send(HarnessChunk::Error(err));
        return;
    }

    let exit = proc.wait();
    let code = exit.code;
    let signal = exit.signal;
    if code != 0 {
        await_stderr_drained();
        let tail = ring.snapshot();
        if is_shutdown_exit(signal.as_deref(), code) {
            state.send(HarnessChunk::Error(HarnessError {
                error: format!(
                    "{harness_id} terminated by {} (host shutting down)",
                    signal.as_deref().unwrap_or("SIGTERM")
                ),
                recoverable: false,
                exit_code: Some(code),
                signal_code: signal,
                stderr_tail: tail,
                ..Default::default()
            }));
            return;
        }
        if !tail.is_empty() {
            log::warn(
                &format!("{harness_id} exited with code {code} — stderr tail"),
                &[("lines", serde_json::json!(tail))],
            );
        }
        let stderr_text = tail.join("\n");
        let exit_error = format!("{harness_id} exited with code {code}");
        // A provider that says how long to wait gets its window honored.
        let retry_after_ms = parse_retry_after_ms(&stderr_text).or_else(|| {
            if classify_failure(&exit_error, None, Some(&stderr_text))
                == HarnessFailureCause::RateLimit
            {
                parse_retry_deadline_ms(&stderr_text, now_ms() as i64)
            } else {
                None
            }
        });
        let signal_suffix = signal
            .as_ref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        state.send(HarnessChunk::Error(HarnessError {
            error: format!("{exit_error}{signal_suffix}"),
            // 127 = command not found — terminal. Anything else is
            // recoverable so the orchestrator tries the next harness.
            recoverable: code != 127,
            exit_code: Some(code),
            signal_code: signal,
            stderr_tail: tail,
            retry_after_ms,
            ..Default::default()
        }));
        return;
    }

    if spec.require_completion && !state.saw_completion {
        await_stderr_drained();
        if !state.saw_error_chunk {
            state.send(HarnessChunk::Error(HarnessError {
                error: format!(
                    "{harness_id} exited 0 without a completion signal (only partial/tool output — likely stopped mid-turn)"
                ),
                recoverable: true,
                stderr_tail: ring.snapshot(),
                ..Default::default()
            }));
        }
        return;
    }

    // Post-tool-text guard (issue #598): a completed turn that ran tools but
    // produced no text after the last tool boundary is a truncated turn.
    if spec.require_completion
        && state.saw_completion
        && state.saw_tool
        && !state.text_after_last_tool
    {
        await_stderr_drained();
        if !state.saw_error_chunk {
            state.send(HarnessChunk::Error(HarnessError {
                error: format!(
                    "{harness_id} completed without reply text after its last tool call (likely stopped mid-turn)"
                ),
                recoverable: true,
                stderr_tail: ring.snapshot(),
                ..Default::default()
            }));
        }
        return;
    }

    let meta = (spec.build_done_meta)(&state.final_text, state.captured.as_ref());
    let final_text = std::mem::take(&mut state.final_text);
    state.send(HarnessChunk::Done {
        final_text,
        final_segment: None,
        meta,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::{KillCause, ReasoningCapture};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::Condvar;

    /// Scripted process: queued stdout/stderr chunks, scripted exit code, and
    /// KillTarget semantics the kill coordinator can drive.
    struct FakeProc {
        stdout: Mutex<VecDeque<Vec<u8>>>,
        stderr: Mutex<VecDeque<Vec<u8>>>,
        stdout_cv: Condvar,
        stderr_cv: Condvar,
        stdin: Mutex<Vec<u8>>,
        stdin_closed: AtomicBool,
        exited: AtomicBool,
        exit_code: AtomicI32,
        signal: Mutex<Option<String>>,
        /// Exit when stdout queue is exhausted (the usual scripted run).
        exit_on_eof: AtomicBool,
        /// Hold stdout open until killed.
        hold_open: AtomicBool,
    }

    impl FakeProc {
        fn new(chunks: Vec<&str>) -> Arc<Self> {
            Arc::new(Self {
                stdout: Mutex::new(chunks.into_iter().map(|s| s.as_bytes().to_vec()).collect()),
                stderr: Mutex::new(VecDeque::new()),
                stdout_cv: Condvar::new(),
                stderr_cv: Condvar::new(),
                stdin: Mutex::new(Vec::new()),
                stdin_closed: AtomicBool::new(false),
                exited: AtomicBool::new(false),
                exit_code: AtomicI32::new(0),
                signal: Mutex::new(None),
                exit_on_eof: AtomicBool::new(true),
                hold_open: AtomicBool::new(false),
            })
        }

        fn with_stderr(self: &Arc<Self>, chunks: Vec<&str>) -> Arc<Self> {
            {
                let mut stderr = self.stderr.lock().unwrap();
                for c in chunks {
                    stderr.push_back(c.as_bytes().to_vec());
                }
            }
            Arc::clone(self)
        }

        fn hold_open(self: &Arc<Self>) -> Arc<Self> {
            self.hold_open.store(true, Ordering::SeqCst);
            self.exit_on_eof.store(false, Ordering::SeqCst);
            Arc::clone(self)
        }

        fn exit_code(self: &Arc<Self>, code: i32) -> Arc<Self> {
            self.exit_code.store(code, Ordering::SeqCst);
            self.exit_on_eof.store(true, Ordering::SeqCst);
            Arc::clone(self)
        }
    }

    impl KillTarget for FakeProc {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }
        fn has_exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
        fn signal_group(&self, graceful: bool) -> bool {
            if self.exited.load(Ordering::SeqCst) {
                return false;
            }
            *self.signal.lock().unwrap() =
                Some(if graceful { "SIGTERM" } else { "SIGKILL" }.into());
            self.exited.store(true, Ordering::SeqCst);
            self.stdout_cv.notify_all();
            self.stderr_cv.notify_all();
            true
        }
    }

    impl HarnessProcess for FakeProc {
        fn write_stdin(&self, data: &[u8]) -> io::Result<()> {
            self.stdin.lock().unwrap().extend_from_slice(data);
            Ok(())
        }
        fn close_stdin(&self) {
            self.stdin_closed.store(true, Ordering::SeqCst);
        }
        fn read_stdout(&self, buf: &mut [u8]) -> io::Result<usize> {
            let mut q = self.stdout.lock().unwrap();
            loop {
                if let Some(front) = q.front_mut() {
                    let n = front.len().min(buf.len());
                    buf[..n].copy_from_slice(&front[..n]);
                    if n == front.len() {
                        q.pop_front();
                    } else {
                        front.drain(..n);
                    }
                    return Ok(n);
                }
                if self.exited.load(Ordering::SeqCst) {
                    return Ok(0);
                }
                if self.hold_open.load(Ordering::SeqCst) {
                    q = self.stdout_cv.wait(q).unwrap();
                    continue;
                }
                if self.exit_on_eof.load(Ordering::SeqCst) {
                    self.exited.store(true, Ordering::SeqCst);
                    self.stderr_cv.notify_all();
                }
                return Ok(0);
            }
        }
        fn read_stderr(&self, buf: &mut [u8]) -> io::Result<usize> {
            let mut q = self.stderr.lock().unwrap();
            loop {
                if let Some(front) = q.front_mut() {
                    let n = front.len().min(buf.len());
                    buf[..n].copy_from_slice(&front[..n]);
                    if n == front.len() {
                        q.pop_front();
                    } else {
                        front.drain(..n);
                    }
                    return Ok(n);
                }
                if !self.exited.load(Ordering::SeqCst) {
                    q = self.stderr_cv.wait(q).unwrap();
                    continue;
                }
                return Ok(0);
            }
        }
        fn wait(&self) -> ExitInfo {
            self.exited.store(true, Ordering::SeqCst);
            let signal = self.signal.lock().unwrap().clone();
            ExitInfo {
                code: self.exit_code.load(Ordering::SeqCst),
                signal,
            }
        }
    }

    fn base_req() -> HarnessRequest {
        HarnessRequest {
            idle_timeout_ms: 30_000,
            ..Default::default()
        }
    }

    /// A spec that parses JSONL objects of the shape
    /// {"type":"text","text":...} / {"type":"progress","note":...} /
    /// {"type":"done"} / {"type":"error","error":...,"terminal":...} /
    /// {"type":"tool","phase":"start"|"end","id":...} /
    /// {"type":"reasoning","text":...,"redacted":true}.
    fn simple_spec(proc: Arc<dyn HarnessProcess>) -> HarnessProcessSpec {
        HarnessProcessSpec {
            proc,
            req: base_req(),
            harness_id: "fake".into(),
            stdin_payload: None,
            parse_event: Box::new(|v| {
                let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match kind {
                    "text" => ParseEventResult::Chunk(HarnessChunk::Text(
                        v.get("text").and_then(|t| t.as_str()).unwrap_or("").into(),
                    )),
                    "progress" => ParseEventResult::Chunk(HarnessChunk::Progress {
                        note: v.get("note").and_then(|t| t.as_str()).unwrap_or("").into(),
                        tool: None,
                    }),
                    "heartbeat" => ParseEventResult::Chunk(HarnessChunk::Heartbeat),
                    "done" => ParseEventResult::Chunk(HarnessChunk::Done {
                        final_text: String::new(),
                        final_segment: None,
                        meta: v
                            .get("meta")
                            .and_then(|m| m.as_object())
                            .cloned()
                            .unwrap_or_default(),
                    }),
                    "error" => ParseEventResult::Chunk(HarnessChunk::Error(HarnessError {
                        error: v
                            .get("error")
                            .and_then(|t| t.as_str())
                            .unwrap_or("err")
                            .into(),
                        recoverable: v
                            .get("recoverable")
                            .and_then(|t| t.as_bool())
                            .unwrap_or(false),
                        terminal: v.get("terminal").and_then(|t| t.as_bool()).unwrap_or(false),
                        ..Default::default()
                    })),
                    "reasoning" => ParseEventResult::Capture(ReasoningCapture {
                        reasoning: v
                            .get("text")
                            .and_then(|t| t.as_str())
                            .map(|s| s.to_string()),
                        redacted: v.get("redacted").and_then(|t| t.as_bool()).unwrap_or(false),
                        chunk: v.get("chunk").map(|_| HarnessChunk::Heartbeat),
                    }),
                    _ => ParseEventResult::None,
                }
            }),
            tool_boundary: Some(Box::new(|v| {
                if v.get("type").and_then(|t| t.as_str()) == Some("tool") {
                    vec![ToolBoundary {
                        start: v.get("phase").and_then(|p| p.as_str()) == Some("start"),
                        id: v.get("id").and_then(|i| i.as_str()).unwrap_or("").into(),
                    }]
                } else {
                    vec![]
                }
            })),
            reasoning_replay: None,
            activity: Box::new(|_, chunk| match chunk {
                HarnessChunk::Text(_) | HarnessChunk::Progress { .. } => {
                    HarnessActivity::Productive
                }
                HarnessChunk::Error(_) => HarnessActivity::Productive,
                HarnessChunk::Replay(_) => HarnessActivity::Model,
                _ => HarnessActivity::Model,
            }),
            build_done_meta: Box::new(|text, captured| {
                let mut meta = captured.cloned().unwrap_or_default();
                meta.insert("textLen".into(), serde_json::json!(text.len()));
                meta
            }),
            progress_note_limit: None,
            on_non_json_line: None,
            on_stderr_line: None,
            flush_tail: false,
            require_completion: false,
            tool_timeout_ms: None,
            early_error: None,
        }
    }

    fn collect(stream: ChunkStream) -> Vec<HarnessChunk> {
        stream.collect()
    }

    #[test]
    fn streams_text_done_and_synthesizes_done_with_meta() {
        let proc = FakeProc::new(vec![
            r#"{"type":"text","text":"hello "}"#,
            "\n",
            r#"{"type":"text","text":"world"}"#,
            "\n",
            r#"{"type":"done","meta":{"usage":7}}"#,
            "\n",
        ]);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        assert_eq!(chunks[0], HarnessChunk::Text("hello ".into()));
        assert_eq!(chunks[1], HarnessChunk::Text("world".into()));
        match &chunks[2] {
            HarnessChunk::Done {
                final_text, meta, ..
            } => {
                assert_eq!(final_text, "hello world");
                assert_eq!(meta.get("usage"), Some(&serde_json::json!(7)));
                assert_eq!(meta.get("textLen"), Some(&serde_json::json!(11)));
            }
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[test]
    fn non_json_lines_become_progress_and_respect_the_note_limit() {
        let proc = FakeProc::new(vec!["plain line\n", r#"{"type":"done"}"#, "\n"]);
        let mut spec = simple_spec(proc);
        spec.progress_note_limit = Some(5);
        let chunks = collect(run_harness_process(spec));
        assert_eq!(
            chunks[0],
            HarnessChunk::Progress {
                note: "plain".into(),
                tool: None
            }
        );
    }

    #[test]
    fn flush_tail_parses_the_final_unterminated_line() {
        let proc = FakeProc::new(vec![
            r#"{"type":"text","text":"a"}"#,
            "\n",
            r#"{"type":"text","text":"b"}"#,
        ]);
        let mut spec = simple_spec(proc);
        spec.flush_tail = true;
        let chunks = collect(run_harness_process(spec));
        assert_eq!(chunks[0], HarnessChunk::Text("a".into()));
        assert_eq!(chunks[1], HarnessChunk::Text("b".into()));
        assert!(
            matches!(chunks.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "ab")
        );
    }

    #[test]
    fn exit_zero_without_completion_signal_is_a_recoverable_error() {
        let proc = FakeProc::new(vec![r#"{"type":"text","text":"partial"}"#, "\n"]);
        let mut spec = simple_spec(proc);
        spec.require_completion = true;
        let chunks = collect(run_harness_process(spec));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert!(e.recoverable);
                assert!(e.error.contains("exited 0 without a completion signal"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn completed_turn_with_no_text_after_the_last_tool_is_a_recoverable_error() {
        let proc = FakeProc::new(vec![
            r#"{"type":"text","text":"narration"}"#,
            "\n",
            r#"{"type":"tool","phase":"start","id":"t1"}"#,
            "\n",
            r#"{"type":"tool","phase":"end","id":"t1"}"#,
            "\n",
            r#"{"type":"done"}"#,
            "\n",
        ]);
        let mut spec = simple_spec(proc);
        spec.require_completion = true;
        let chunks = collect(run_harness_process(spec));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert!(e.recoverable);
                assert!(e
                    .error
                    .contains("completed without reply text after its last tool call"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn completed_turn_with_text_after_the_last_tool_is_done() {
        let proc = FakeProc::new(vec![
            r#"{"type":"text","text":"narration"}"#,
            "\n",
            r#"{"type":"tool","phase":"start","id":"t1"}"#,
            "\n",
            r#"{"type":"tool","phase":"end","id":"t1"}"#,
            "\n",
            r#"{"type":"text","text":"answer"}"#,
            "\n",
            r#"{"type":"done"}"#,
            "\n",
        ]);
        let mut spec = simple_spec(proc);
        spec.require_completion = true;
        let chunks = collect(run_harness_process(spec));
        assert!(
            matches!(chunks.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "narrationanswer")
        );
    }

    #[test]
    fn completion_gate_stays_quiet_when_a_parser_error_already_surfaced() {
        let proc = FakeProc::new(vec![
            r#"{"type":"error","error":"is_error result","recoverable":true}"#,
            "\n",
        ]);
        let mut spec = simple_spec(proc);
        spec.require_completion = true;
        let chunks = collect(run_harness_process(spec));
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert!(matches!(&chunks[0], HarnessChunk::Error(e) if e.error == "is_error result"));
    }

    #[test]
    fn terminal_policy_error_kills_and_drops_everything_after() {
        let proc = FakeProc::new(vec![
            r#"{"type":"text","text":"before"}"#,
            "\n",
            r#"{"type":"error","error":"policy","terminal":true}"#,
            "\n",
            r#"{"type":"text","text":"after"}"#,
            "\n",
        ]);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert_eq!(chunks[0], HarnessChunk::Text("before".into()));
        assert!(matches!(&chunks[1], HarnessChunk::Error(e) if e.error == "policy" && e.terminal));
    }

    #[test]
    fn nonzero_exit_carries_stderr_tail_and_retry_after() {
        let proc = FakeProc::new(vec![])
            .with_stderr(vec!["Error: too many requests, retry-after: 30\n"])
            .exit_code(1);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.error, "fake exited with code 1");
                assert!(e.recoverable);
                assert_eq!(e.exit_code, Some(1));
                assert_eq!(e.retry_after_ms, Some(30_000));
                assert!(e
                    .stderr_tail
                    .iter()
                    .any(|l| l.contains("too many requests")));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn exit_127_is_not_recoverable() {
        let proc = FakeProc::new(vec![]).exit_code(127);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.error, "fake exited with code 127");
                assert!(!e.recoverable);
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn shutdown_signal_is_a_terminal_error() {
        let proc = FakeProc::new(vec![]).exit_code(143);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert!(!e.recoverable);
                assert!(e
                    .error
                    .contains("terminated by SIGTERM (host shutting down)"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn idle_kill_yields_the_timeout_error_chunk_with_the_stderr_tail() {
        let proc = FakeProc::new(vec![]).hold_open();
        let mut spec = simple_spec(Arc::clone(&proc) as Arc<dyn HarnessProcess>);
        spec.req.idle_timeout_ms = 150;
        // stderr arrives after the process is killed; queued chunk is drained
        // once abandoned frees the hold.
        let stderr_proc = Arc::clone(&proc);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stderr_proc
                .stderr
                .lock()
                .unwrap()
                .push_back(b"wedged tool\n".to_vec());
            stderr_proc.stderr_cv.notify_all();
        });
        let chunks = collect(run_harness_process(spec));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.kill_cause, Some(KillCause::Idle));
                assert!(e.error.contains("timed out after 150ms with no output"));
                assert!(e.recoverable);
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn stdin_payload_is_written_then_closed() {
        let proc = FakeProc::new(vec![r#"{"type":"done"}"#, "\n"]);
        let mut spec = simple_spec(Arc::clone(&proc) as Arc<dyn HarnessProcess>);
        spec.stdin_payload = Some("{\"hello\":1}".into());
        let _ = collect(run_harness_process(spec));
        assert_eq!(*proc.stdin.lock().unwrap(), b"{\"hello\":1}".to_vec());
        assert!(proc.stdin_closed.load(Ordering::SeqCst));
    }

    #[test]
    fn stderr_is_redacted_and_capped_before_entering_the_tail() {
        let long_line = format!("Bearer sk-ant-{}\n", "x".repeat(600));
        let proc = FakeProc::new(vec![])
            .with_stderr(vec![&long_line])
            .exit_code(2);
        let chunks = collect(run_harness_process(simple_spec(proc)));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                for line in &e.stderr_tail {
                    assert!(line.encode_utf16().count() <= 500);
                    assert!(!line.contains("sk-ant-"), "leaked secret: {line}");
                }
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn early_error_wins_over_the_exit_code() {
        let proc = FakeProc::new(vec![]).exit_code(1);
        let mut spec = simple_spec(proc);
        spec.early_error = Some(Box::new(|| {
            Some(HarnessError {
                error: "api error 529 overloaded".into(),
                recoverable: true,
                http_status: Some(529),
                ..Default::default()
            })
        }));
        let chunks = collect(run_harness_process(spec));
        match chunks.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.error, "api error 529 overloaded");
                assert_eq!(e.http_status, Some(529));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn replay_emits_reasoning_after_a_quiet_window() {
        let proc = FakeProc::new(vec![
            r#"{"type":"reasoning","text":"thinking hard","chunk":true}"#,
            "\n",
        ])
        .hold_open();
        let mut spec = simple_spec(proc);
        spec.req.idle_timeout_ms = 2_000;
        spec.reasoning_replay = Some(ReasoningReplayOverrides {
            quiet_window_ms: Some(60),
            min_interval_ms: Some(0),
            ..Default::default()
        });
        let mut out = Vec::new();
        let mut iter = run_harness_process(spec);
        // First chunk is the heartbeat the capture continued with, then the
        // replay once the quiet window passes.
        for c in iter.by_ref() {
            let replay = matches!(c, HarnessChunk::Replay(_));
            out.push(c);
            if replay {
                break;
            }
        }
        assert!(matches!(out[0], HarnessChunk::Heartbeat));
        assert_eq!(
            out.get(1),
            Some(&HarnessChunk::Replay("thinking hard".into()))
        );
    }

    #[test]
    fn shutdown_exit_table() {
        assert!(is_shutdown_exit(Some("SIGTERM"), 0));
        assert!(is_shutdown_exit(Some("SIGINT"), 0));
        assert!(is_shutdown_exit(Some("SIGHUP"), 0));
        assert!(is_shutdown_exit(None, 143));
        assert!(is_shutdown_exit(None, 130));
        assert!(is_shutdown_exit(None, 129));
        assert!(!is_shutdown_exit(Some("SIGKILL"), 137));
        assert!(!is_shutdown_exit(None, 137));
        assert!(!is_shutdown_exit(None, 1));
    }
}

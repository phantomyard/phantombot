//! Resume-with-context (src/orchestrator/resume.ts): recover a turn killed by
//! the idle watchdog AFTER it had already produced output (issue #459).
//!
//! The trade: the old guarantee was "never silently replay a side effect"; the
//! new one is "never silently drop a turn". The recovery attempt is told which
//! calls were in flight and instructed to VERIFY current state before redoing
//! any of them. Harness-agnostic: the idle watchdog and the chunk stream are
//! orchestrator-level.

use crate::turn::harness::{HarnessChunk, HarnessRequest, KillCause};

/// Recovery respawns allowed per harness per turn. One.
pub const MAX_RESUME_ATTEMPTS: u32 = 1;

/// Cap on narration carried into the preamble (chars, tail-truncated).
const MAX_NARRATION_CHARS: usize = 2_000;

/// Cap on how many in-flight tool calls the preamble lists.
const MAX_TOOL_CALLS: usize = 20;

/// `slice(-n)` in UTF-16 code units, as JavaScript's `String.slice` counts.
fn utf16_tail(s: &str, max_units: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= max_units {
        return s.to_string();
    }
    String::from_utf16_lossy(&units[units.len() - max_units..])
}

/// Accumulator for one harness attempt's partial output — the "chunk log" the
/// recovery preamble is built from.
///
/// Records only what a resumed attempt needs. Heartbeats are ignored.
#[derive(Debug, Clone, Default)]
pub struct PartialAttempt {
    narration: String,
    tools: Vec<String>,
    tools_dropped: usize,
    other_progress: usize,
}

impl PartialAttempt {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one chunk from the live stream into the log.
    pub fn record(&mut self, chunk: &HarnessChunk) {
        match chunk {
            HarnessChunk::Text(text) => {
                self.narration.push_str(text);
            }
            HarnessChunk::Progress { tool, .. } => {
                // ONLY a structured `chunk.tool` is a started tool call.
                let Some(tool) = tool else {
                    self.other_progress += 1;
                    return;
                };
                let note = tool.title.trim();
                if note.is_empty() {
                    return;
                }
                if self.tools.len() < MAX_TOOL_CALLS {
                    self.tools.push(note.to_string());
                } else {
                    self.tools_dropped += 1;
                }
            }
            _ => {}
        }
    }

    /// Did this attempt produce anything a resume could build on?
    pub fn produced_output(&self) -> bool {
        !self.narration.trim().is_empty() || !self.tools.is_empty()
    }

    /// Narration the user has ALREADY seen, tail-truncated to the cap.
    pub fn text(&self) -> String {
        let t = self.narration.trim();
        if t.encode_utf16().count() > MAX_NARRATION_CHARS {
            format!("\u{2026}{}", utf16_tail(t, MAX_NARRATION_CHARS))
        } else {
            t.to_string()
        }
    }

    /// Tool-call titles seen starting, in order.
    pub fn tool_calls(&self) -> Vec<String> {
        self.tools.clone()
    }

    /// Tool calls elided by the cap, so the preamble can say so honestly.
    pub fn dropped_tool_calls(&self) -> usize {
        self.tools_dropped
    }

    /// Non-tool progress lines seen (diagnostics, liveness). Diagnostic only —
    /// deliberately NOT part of `produced_output` and never quoted at the model.
    pub fn non_tool_progress(&self) -> usize {
        self.other_progress
    }

    /// The raw, untruncated streamed text, for terminal-`done` reconciliation.
    pub fn raw_text(&self) -> &str {
        &self.narration
    }
}

/// Should this error chunk trigger a recovery respawn of the SAME harness?
pub fn should_resume(
    chunk: &HarnessChunk,
    partial: &PartialAttempt,
    resume_attempts_used: u32,
) -> bool {
    let HarnessChunk::Error(err) = chunk else {
        return false;
    };
    if err.kill_cause != Some(KillCause::Idle) {
        return false;
    }
    if err.terminal {
        return false;
    }
    if !partial.produced_output() {
        return false;
    }
    resume_attempts_used < MAX_RESUME_ATTEMPTS
}

/// Build the recovery preamble handed to the respawned attempt.
pub fn build_resume_preamble(partial: &PartialAttempt) -> String {
    let mut lines: Vec<String> = vec![
        "[phantombot — automatic recovery of an interrupted turn]".to_string(),
        String::new(),
        "Your previous attempt at this turn was terminated mid-flight: it stopped \
          producing output and was killed by the idle watchdog. This is a fresh \
          process with no memory of that attempt beyond what is quoted below."
            .to_string(),
    ];

    let said = partial.text();
    if !said.is_empty() {
        lines.push(String::new());
        lines.push(
            "You had already streamed this to the user, and they can see it — do not repeat it:"
                .to_string(),
        );
        lines.push("---".to_string());
        lines.push(said);
        lines.push("---".to_string());
    }

    let calls = partial.tool_calls();
    if !calls.is_empty() {
        lines.push(String::new());
        lines.push("You had started these tool calls, most recent last:".to_string());
        for c in &calls {
            lines.push(format!("  - {c}"));
        }
        if partial.dropped_tool_calls() > 0 {
            lines.push(format!(
                "  - (…and {} more, not listed)",
                partial.dropped_tool_calls()
            ));
        }
        lines.push(String::new());
        lines.push(
            "Each of those MAY OR MAY NOT have applied. Their results were lost with \
              the interrupted process, and the stall may have happened before, \
              during or after any of them. VERIFY the current state before redoing\
              any call that changes anything — writes, commits, sends, payments,\
              deletions. Read first, then act only on what you find."
                .to_string(),
        );
    }

    lines.push(String::new());
    lines.push(
        "The user has not received a completed reply. Pick up where you left off \
          and finish the turn."
            .to_string(),
    );
    lines.join("\n")
}

/// The request for the recovery attempt: the original turn, plus the preamble.
pub fn build_resume_request(req: &HarnessRequest, partial: &PartialAttempt) -> HarnessRequest {
    let mut out = req.clone();
    out.user_message = format!("{}\n\n{}", req.user_message, build_resume_preamble(partial));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::HarnessError;
    use crate::turn::tool_note::ToolCallDetail;

    fn detail(title: &str) -> ToolCallDetail {
        ToolCallDetail {
            title: title.to_string(),
            ..Default::default()
        }
    }

    fn idle_err() -> HarnessChunk {
        HarnessChunk::Error(HarnessError {
            kill_cause: Some(KillCause::Idle),
            ..Default::default()
        })
    }

    #[test]
    fn heartbeat_and_non_tool_progress_are_not_output() {
        let mut p = PartialAttempt::new();
        p.record(&HarnessChunk::Heartbeat);
        p.record(&HarnessChunk::Progress {
            note: "warning".into(),
            tool: None,
        });
        assert!(!p.produced_output());
        assert_eq!(p.non_tool_progress(), 1);
        assert!(!should_resume(&idle_err(), &p, 0));
    }

    #[test]
    fn blank_tool_title_is_ignored() {
        let mut p = PartialAttempt::new();
        p.record(&HarnessChunk::Progress {
            note: "".into(),
            tool: Some(detail("   ")),
        });
        assert!(!p.produced_output());
        assert_eq!(p.tool_calls().len(), 0);
    }

    #[test]
    fn tool_calls_capped_and_dropped_counted() {
        let mut p = PartialAttempt::new();
        for i in 0..25 {
            p.record(&HarnessChunk::Progress {
                note: String::new(),
                tool: Some(detail(&format!("tool {i}"))),
            });
        }
        assert_eq!(p.tool_calls().len(), MAX_TOOL_CALLS);
        assert_eq!(p.dropped_tool_calls(), 5);
        assert!(p.produced_output());
    }

    #[test]
    fn should_resume_only_on_non_terminal_idle_with_output_and_budget() {
        let mut p = PartialAttempt::new();
        p.record(&HarnessChunk::Text("hi".into()));
        assert!(should_resume(&idle_err(), &p, 0));
        assert!(!should_resume(&idle_err(), &p, 1));
        assert!(!should_resume(&HarnessChunk::Text("x".into()), &p, 0));
        let mut term = HarnessError {
            kill_cause: Some(KillCause::Idle),
            terminal: true,
            ..Default::default()
        };
        assert!(!should_resume(&HarnessChunk::Error(term.clone()), &p, 0));
        term.terminal = false;
        term.kill_cause = Some(KillCause::Timeout);
        assert!(!should_resume(&HarnessChunk::Error(term), &p, 0));
        let empty = PartialAttempt::new();
        assert!(!should_resume(&idle_err(), &empty, 0));
    }

    #[test]
    fn narration_tail_truncated_in_utf16_units() {
        let mut p = PartialAttempt::new();
        let s = format!("{}{}", "a".repeat(2005), "\u{1f600}");
        p.record(&HarnessChunk::Text(s));
        let out = p.text();
        // "…" + last 2000 UTF-16 units; emoji is 2 units, so 1998 a's + emoji.
        assert_eq!(out, format!("\u{2026}{}\u{1f600}", "a".repeat(1998)));
        assert_eq!(p.raw_text().len(), 2005 + 4);
    }

    #[test]
    fn preamble_quotes_narration_and_tool_calls() {
        let mut p = PartialAttempt::new();
        p.record(&HarnessChunk::Text("  working on it\n".into()));
        p.record(&HarnessChunk::Progress {
            note: String::new(),
            tool: Some(detail("bash")),
        });
        let pre = build_resume_preamble(&p);
        assert!(pre.starts_with("[phantombot — automatic recovery of an interrupted turn]\n\n"));
        assert!(pre.contains("do not repeat it:\n---\nworking on it\n---"));
        assert!(pre.contains("  - bash"));
        assert!(pre.contains("MAY OR MAY NOT have applied"));
        assert!(pre.ends_with("Pick up where you left off and finish the turn."));
    }

    #[test]
    fn preamble_without_output_has_no_quotes() {
        let p = PartialAttempt::new();
        let pre = build_resume_preamble(&p);
        assert!(!pre.contains("---"));
        assert!(!pre.contains("tool calls"));
        assert!(pre.contains("The user has not received a completed reply."));
    }

    #[test]
    fn preamble_reports_dropped_tool_calls() {
        let mut p = PartialAttempt::new();
        for i in 0..22 {
            p.record(&HarnessChunk::Progress {
                note: String::new(),
                tool: Some(detail(&format!("t{i}"))),
            });
        }
        let pre = build_resume_preamble(&p);
        assert!(pre.contains("  - (…and 2 more, not listed)"));
    }

    #[test]
    fn resume_request_appends_preamble_to_user_message() {
        let req = HarnessRequest {
            user_message: "do the thing".into(),
            system_prompt: "sys".into(),
            ..Default::default()
        };
        let mut p = PartialAttempt::new();
        p.record(&HarnessChunk::Text("partial".into()));
        let out = build_resume_request(&req, &p);
        assert!(out
            .user_message
            .starts_with("do the thing\n\n[phantombot — automatic recovery"));
        assert_eq!(out.system_prompt, "sys");
        assert_eq!(req.user_message, "do the thing");
    }
}

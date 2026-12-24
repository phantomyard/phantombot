//! In-memory per-conversation catch-up buffer for PhantomChat groups
//! (`src/channels/core/routing.ts` `GroupChatState.buffer` and the
//! `groupBufferText` helper in `src/channels/phantomchat/server.ts`).
//!
//! Messages a bot stayed quiet on (and messages replayed after a restart) are
//! kept as short lines and prepended to the next group turn this bot answers,
//! so it reads the room before the message that woke it.

use super::routing::{format_group_context, GROUP_BUFFER_MAX};

/// Cap on the characters one buffered message contributes (JS string length,
/// i.e. UTF-16 code units), so the preamble stays bounded.
pub const GROUP_BUFFER_TEXT_MAX: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferEntry {
    pub from: String,
    pub text: String,
    pub delivered: bool,
    pub sender: Option<String>,
    pub ids: Vec<String>,
}

/// The rolling buffer for one group conversation. Intentionally in-memory:
/// a restart refills it from the relay history replay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupChatState {
    pub buffer: Vec<BufferEntry>,
}

/// JS `String.prototype.length` prefix (`s.slice(0, max)`): counts UTF-16
/// code units, and a surrogate pair is never split.
fn utf16_prefix(s: &str, max: usize) -> &str {
    let mut units = 0usize;
    for (index, c) in s.char_indices() {
        let width = c.len_utf16();
        if units + width > max {
            return &s[..index];
        }
        units += width;
    }
    s
}

/// Media envelope kinds the PWA writes: `voice`, `image`, `video`, `gif`, `file`.
fn media_kind(content: &str) -> Option<String> {
    let envelope = serde_json::from_str::<serde_json::Value>(content).ok()?;
    let kind = envelope
        .get("type")
        .and_then(serde_json::Value::as_str)?
        .to_owned();
    match kind.as_str() {
        "voice" | "image" | "video" => Some(kind),
        "gif" | "file" => Some("file".to_owned()),
        _ => None,
    }
}

/// What a group message contributes to the catch-up buffer: its trimmed text
/// (capped at [`GROUP_BUFFER_TEXT_MAX`], with a truncation marker), or a short
/// label for bare media like `[voice]`. Empty when there is nothing to say.
pub fn buffer_text(content: &str) -> String {
    let text = match super::phantomchat::transport::message_text(content) {
        // A card action marker is the app's plumbing, not the person's words
        // (TS strips it in the transport, channel.ts:702, before the message
        // reaches the catch-up buffer or a turn).
        Some(text) => super::openui::extract_card_action(text.trim()).0,
        None => String::new(),
    };
    if text.encode_utf16().count() > GROUP_BUFFER_TEXT_MAX {
        return format!(
            "{} …(truncated)",
            utf16_prefix(&text, GROUP_BUFFER_TEXT_MAX)
        );
    }
    if !text.is_empty() {
        return text;
    }
    media_kind(content)
        .map(|kind| format!("[{kind}]"))
        .unwrap_or_default()
}

impl GroupChatState {
    fn push(&mut self, entry: BufferEntry) {
        self.buffer.push(entry);
        while self.buffer.len() > GROUP_BUFFER_MAX {
            self.buffer.remove(0);
        }
    }

    /// Buffer a message this bot did not answer, so the next turn sees it.
    pub fn record_quiet(
        &mut self,
        from: impl Into<String>,
        text: impl Into<String>,
        sender: Option<&str>,
        ids: &[String],
    ) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.push(BufferEntry {
            from: from.into(),
            text,
            delivered: false,
            sender: sender.map(str::to_owned),
            ids: ids.to_vec(),
        });
    }

    /// Buffer the message this bot is answering, already delivered so it is
    /// never replayed into a later preamble. Caller takes the context first.
    pub fn record_replied(&mut self, from: impl Into<String>, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.push(BufferEntry {
            from: from.into(),
            text,
            delivered: true,
            sender: None,
            ids: Vec::new(),
        });
    }

    /// Mark everything buffered as already seen (our own replayed message is
    /// a marker that everything before it was in a turn we answered).
    pub fn mark_delivered(&mut self) {
        for entry in &mut self.buffer {
            entry.delivered = true;
        }
    }

    /// The catch-up preamble for a waking turn: undelivered lines only, oldest
    /// first. Marks everything delivered so the next turn does not repeat it.
    pub fn take_context(&mut self) -> Option<String> {
        self.take_context_with_sources().0
    }

    /// [`Self::take_context`] plus, per carried line, its sender and ids so a
    /// delete-for-everyone that lands while the turn runs is re-applied
    /// (TS `contextCarried` + `reapplyDeletes`).
    pub fn take_context_with_sources(&mut self) -> (Option<String>, Vec<(String, Vec<String>)>) {
        let carried: Vec<BufferEntry> = self
            .buffer
            .iter()
            .filter(|entry| !entry.delivered)
            .cloned()
            .collect();
        let sources: Vec<(String, Vec<String>)> = carried
            .iter()
            .filter_map(|entry| {
                let sender = entry.sender.clone()?;
                (!entry.ids.is_empty()).then(|| (sender, entry.ids.clone()))
            })
            .collect();
        let entries: Vec<(String, String)> = carried
            .iter()
            .map(|entry| (entry.from.clone(), entry.text.clone()))
            .collect();
        self.mark_delivered();
        if entries.is_empty() {
            return (None, sources);
        }
        (Some(format_group_context(&entries)), sources)
    }
}

/// Buffer label for a sender: PhantomChat's short hex when no profile name is
/// resolved (`hex.slice(0, 8) + "…"`).
pub fn sender_label(hex: &str) -> String {
    let short: String = hex.chars().take(8).collect();
    format!("{short}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_text_trims_truncates_and_labels_media() {
        assert_eq!(buffer_text("  hello there \n"), "hello there");
        assert_eq!(
            buffer_text(r#"{"type":"text","content":"  from the envelope "}"#),
            "from the envelope"
        );
        assert_eq!(buffer_text("a".repeat(1_999).as_str()), "a".repeat(1_999));
        assert_eq!(
            buffer_text("b".repeat(2_001).as_str()),
            format!("{} …(truncated)", "b".repeat(GROUP_BUFFER_TEXT_MAX))
        );
        assert_eq!(buffer_text(r#"{"type":"voice"}"#), "[voice]");
        assert_eq!(buffer_text(r#"{"type":"image"}"#), "[image]");
        assert_eq!(buffer_text(r#"{"type":"gif"}"#), "[file]");
        assert_eq!(buffer_text(r#"{"type":"presence-ping"}"#), "");
        assert_eq!(buffer_text("   "), "");
    }

    #[test]
    fn buffer_text_keeps_a_card_action_marker_out_of_the_room() {
        let marker = crate::channels::openui::encode_card_action_marker(&[(
            "v".to_string(),
            serde_json::json!(1),
        )]);
        assert_eq!(
            buffer_text(&format!("Stopped the job\n{marker}")),
            "Stopped the job"
        );
        assert_eq!(buffer_text(&marker), "");
    }

    #[test]
    fn truncation_counts_utf16_code_units() {
        // An emoji is two UTF-16 units: one over the cap is cut as a whole,
        // matching JS `slice(0, max)` landing between code units.
        let text = format!("{}😀", "a".repeat(GROUP_BUFFER_TEXT_MAX - 1));
        assert_eq!(
            buffer_text(&text),
            format!("{} …(truncated)", "a".repeat(GROUP_BUFFER_TEXT_MAX - 1))
        );
    }

    #[test]
    fn quiet_lines_are_delivered_once_as_a_preamble() {
        let mut state = GroupChatState::default();
        state.record_quiet("11111111…", "first", Some("1111"), &[]);
        state.record_quiet("22222222…", "second", Some("2222"), &[]);
        let context = state.take_context().expect("context preamble");
        assert_eq!(
            context,
            "[Recent group messages you saw but didn't reply to, for context:\n11111111…: first\n22222222…: second\n]"
        );
        assert_eq!(state.take_context(), None);
        // A later quiet line still makes a fresh preamble.
        state.record_quiet("11111111…", "third", None, &[]);
        assert!(state.take_context().unwrap().contains("11111111…: third"));
    }

    #[test]
    fn replied_and_replayed_lines_are_not_repeated() {
        let mut state = GroupChatState::default();
        state.record_quiet("a", "old", None, &[]);
        state.record_replied("me", "my reply");
        assert_eq!(
            state.take_context().unwrap(),
            "[Recent group messages you saw but didn't reply to, for context:\na: old\n]"
        );
        state.record_quiet("a", "kept", None, &[]);
        state.record_quiet("a", "cleared", None, &[]);
        state.mark_delivered();
        assert_eq!(state.take_context(), None);
    }

    #[test]
    fn buffer_is_capped_and_ignores_empty_lines() {
        let mut state = GroupChatState::default();
        state.record_quiet("a", "", None, &[]);
        assert!(state.buffer.is_empty());
        for index in 0..(GROUP_BUFFER_MAX + 5) {
            state.record_quiet("a", format!("line {index}"), None, &[]);
        }
        assert_eq!(state.buffer.len(), GROUP_BUFFER_MAX);
        assert_eq!(state.buffer[0].text, "line 5");
    }

    #[test]
    fn carried_context_keeps_each_lines_sender_and_ids_once() {
        let mut state = GroupChatState::default();
        state.record_quiet(
            "11111111…",
            "first",
            Some("1111"),
            &["a1".into(), "r1".into()],
        );
        state.record_replied("22222222…", "answered");
        state.record_quiet("33333333…", "no ids", Some("3333"), &[]);
        let (context, sources) = state.take_context_with_sources();
        assert!(context.unwrap().contains("11111111…: first"));
        assert_eq!(
            sources,
            vec![("1111".to_string(), vec!["a1".to_string(), "r1".to_string()])]
        );
        // Delivered lines are never carried twice.
        state.record_quiet("44444444…", "later", Some("4444"), &["x".into()]);
        assert_eq!(
            state.take_context_with_sources().1,
            vec![("4444".to_string(), vec!["x".to_string()])]
        );
        assert!(state.take_context_with_sources().1.is_empty());
    }

    #[test]
    fn sender_label_is_the_short_hex() {
        assert_eq!(sender_label("aabbccddeeff"), "aabbccdd…");
        assert_eq!(sender_label("aabb"), "aabb…");
    }
}

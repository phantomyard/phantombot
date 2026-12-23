//! Final reply selection shared by native interactive channels.

use std::cell::RefCell;

use crate::turn::harness::{AbortSignal, HarnessChunk, KillCause};
use crate::turn::interrupted::{persist_interrupted_turn, InterruptedTurnInput};
use crate::turn::orchestrator::{is_silence_token, run_turn_streaming, TurnError, TurnInput};
use crate::turn::recovery::{generate_recovery_reply, RecoveryReplyInput};

const PHANTOMCHAT_FAILURE_REPLY: &str =
    "⚠️ That turn failed before I could finish — please ask me again.";

#[derive(Clone, Copy)]
pub enum ReplyChannel {
    Telegram,
    PhantomChat { woken_by_phantom: bool },
}

/// Final output for the transport. Recovery text replaces a partial reply.
#[derive(Debug, PartialEq, Eq)]
pub enum ChannelReply {
    Silent,
    Completed(String),
    Recovered(String),
}

/// One finished channel turn: the reply to deliver plus whether the harness
/// actually completed it. Post-turn work that TS runs out of band (durable
/// fact extraction) only applies to a completed turn.
pub struct ChannelTurnResult {
    pub reply: ChannelReply,
    pub succeeded: bool,
}

impl ChannelTurnResult {
    fn new(reply: ChannelReply, succeeded: bool) -> Self {
        Self { reply, succeeded }
    }
}

/// Execute a channel turn with the same cancellation signal used for stream
/// delivery and recovery. The transport must also check this signal at send time.
pub fn run_channel_turn(
    channel: ReplyChannel,
    mut input: TurnInput<'_>,
    effective_signal: &AbortSignal,
    on_chunk: &dyn Fn(&HarnessChunk),
) -> Result<ChannelTurnResult, TurnError> {
    if effective_signal.is_aborted() {
        return Ok(ChannelTurnResult::new(ChannelReply::Silent, false));
    }
    input.signal = Some(effective_signal.clone());
    let partial = RefCell::new(String::new());
    let chunks = run_turn_streaming(
        &input,
        Some(&|chunk| {
            if let HarnessChunk::Text(text) = chunk {
                partial.borrow_mut().push_str(text);
            }
            if !effective_signal.is_aborted() {
                on_chunk(chunk);
            }
        }),
    );
    let partial = partial.into_inner();
    let failure = || {
        recover_failed_turn(
            channel,
            RecoveryReplyInput {
                harnesses: input.harnesses,
                user_message: input.user_message,
                persona_name: Some(input.persona),
                working_dir: None,
                signal: Some(effective_signal),
            },
            effective_signal,
        )
        .map_or(ChannelReply::Silent, ChannelReply::Recovered)
    };
    let terminal = chunks.as_ref().ok().and_then(|chunks| {
        chunks
            .iter()
            .rev()
            .find(|chunk| matches!(chunk, HarnessChunk::Done { .. } | HarnessChunk::Error(_)))
    });
    if effective_signal.is_aborted() {
        if !input.no_history && !matches!(terminal, Some(HarnessChunk::Done { .. })) {
            persist_interrupted_turn(&InterruptedTurnInput {
                memory: input.memory,
                persona: input.persona,
                conversation: input.conversation,
                reason: &effective_signal
                    .abort_reason()
                    .unwrap_or_else(|| "aborted".into()),
                user_message: input.user_message,
                partial_reply: Some(&partial),
                trusted: input.trusted,
                channel: match channel {
                    ReplyChannel::Telegram => "telegram",
                    ReplyChannel::PhantomChat { .. } => "phantomchat",
                },
            });
        }
        return Ok(ChannelTurnResult::new(ChannelReply::Silent, false));
    }
    match terminal {
        Some(HarnessChunk::Done {
            final_text, meta, ..
        }) => {
            // The stream ends before its closing chunk, which carries the reply
            // mode the model asked for.
            terminal.into_iter().for_each(on_chunk);
            if meta.get("silentReply").and_then(serde_json::Value::as_bool) == Some(true) {
                return Ok(ChannelTurnResult::new(ChannelReply::Silent, true));
            }
            Ok(ChannelTurnResult::new(
                completed_reply(channel, final_text, failure),
                true,
            ))
        }
        Some(HarnessChunk::Error(error))
            if error.terminal || error.kill_cause == Some(KillCause::Aborted) =>
        {
            Ok(ChannelTurnResult::new(ChannelReply::Silent, false))
        }
        Some(HarnessChunk::Error(_)) => Ok(ChannelTurnResult::new(failure(), false)),
        _ => match chunks {
            Ok(_) => Ok(ChannelTurnResult::new(
                completed_reply(channel, &partial, failure),
                false,
            )),
            // A turn that threw is answered like one that failed.
            Err(error) => {
                crate::log::error(
                    "channel turn threw",
                    &[("error", serde_json::json!(format!("{error:?}")))],
                );
                Ok(ChannelTurnResult::new(failure(), false))
            }
        },
    }
}

fn completed_reply(
    channel: ReplyChannel,
    text: &str,
    recover: impl FnOnce() -> ChannelReply,
) -> ChannelReply {
    // Telegram answers an empty reply too: `(no reply)` in a DM.
    if matches!(channel, ReplyChannel::Telegram) || !crate::js::trim(text).is_empty() {
        ChannelReply::Completed(text.to_owned())
    } else if matches!(
        channel,
        ReplyChannel::PhantomChat {
            woken_by_phantom: true
        }
    ) {
        recover()
    } else {
        ChannelReply::Silent
    }
}

/// The failure reply replaces any streamed text. A PhantomChat caller should
/// keep its typing indicator active until this call returns and check the same
/// signal immediately before sending.
pub fn recover_failed_turn<'a>(
    channel: ReplyChannel,
    mut input: RecoveryReplyInput<'a>,
    effective_signal: &'a AbortSignal,
) -> Option<String> {
    input.signal = Some(effective_signal);
    recover(channel, effective_signal, || generate_recovery_reply(input))
}

fn recover(
    channel: ReplyChannel,
    signal: &AbortSignal,
    generate: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if signal.is_aborted() {
        return None;
    }
    let text = generate();
    if signal.is_aborted() {
        return None;
    }
    match channel {
        ReplyChannel::Telegram => text,
        ReplyChannel::PhantomChat { woken_by_phantom } => Some(
            text.filter(|text| !woken_by_phantom || !is_silence_token(text))
                .unwrap_or_else(|| PHANTOMCHAT_FAILURE_REPLY.to_owned()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_failure_preserves_channel_specific_reply() {
        let signal = AbortSignal::new();
        assert_eq!(recover(ReplyChannel::Telegram, &signal, || None), None);
        let phantomchat = ReplyChannel::PhantomChat {
            woken_by_phantom: true,
        };
        for text in [None, Some("SILENT".into())] {
            assert_eq!(
                recover(phantomchat, &signal, || text).as_deref(),
                Some(PHANTOMCHAT_FAILURE_REPLY)
            );
        }
        assert_eq!(
            recover(phantomchat, &signal, || Some("Try again?".into())).as_deref(),
            Some("Try again?")
        );
    }

    #[test]
    fn shutdown_suppresses_recovery_output_and_fallback_on_both_channels() {
        for channel in [
            ReplyChannel::Telegram,
            ReplyChannel::PhantomChat {
                woken_by_phantom: false,
            },
        ] {
            let shutdown = AbortSignal::new();
            let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
            assert_eq!(
                recover(channel, &effective, || {
                    shutdown.abort_with_reason("shutdown");
                    Some("Try again?".into())
                }),
                None
            );
            assert_eq!(
                recover(channel, &effective, || panic!("recovery after shutdown")),
                None
            );
        }
    }
}

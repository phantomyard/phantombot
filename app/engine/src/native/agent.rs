//! The model loop: call the model, run the tools it asks for, repeat until it
//! answers.
//!
//! What it reports is pi's `--mode json` event stream, so the harness reads
//! this engine with the parser, watchdogs and replay rules it already has.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rig_core::completion::{
    CompletionRequest, CompletionResponse, FinishReason, GenerationOptions, Message, OnUnsupported,
};
use rig_core::message::{
    AssistantContent, AssistantMessage, DocumentSourceKind, Image, ImageMediaType, Text,
    ToolResultContent, UserContent,
};
use rig_core::streaming::{Item, PartKind, StreamEvent};
use rig_core::ProviderError;
use serde_json::{json, Value};

use super::provider::Brain;
use super::tools::{Call, CallOutput, Tools};
use crate::turn::harness::AbortSignal;

/// pi's defaults: three retries, 2 s doubling.
const MAX_RETRIES: u32 = 3;
const RETRY_BASE: Duration = Duration::from_secs(2);
const RESERVE_TOKENS: u64 = 16_384;
const KEEP_RECENT_TOKENS: usize = 20_000;
const TOOL_RESULT_SUMMARY_CHARS: usize = 2_000;
const IMAGE_CHARS: usize = 4_800;

const SUMMARY_SYSTEM: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const SUMMARY_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// Where events go. Tool threads report too.
pub type Emit<'a> = &'a (dyn Fn(Value) + Sync);

/// Why a turn gave no finished answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Aborted,
    Model(String),
}

/// A finished turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Finished {
    /// The last message's text.
    pub text: String,
    pub turns: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

pub struct Agent<'a> {
    pub brain: &'a Brain,
    pub system: &'a str,
    pub tools: &'a mut Tools,
    pub emit: Emit<'a>,
    pub abort: &'a AbortSignal,
    /// The wait before the first retry; tests shorten it.
    pub retry_base: Duration,
}

pub fn new<'a>(
    brain: &'a Brain,
    system: &'a str,
    tools: &'a mut Tools,
    emit: Emit<'a>,
    abort: &'a AbortSignal,
) -> Agent<'a> {
    Agent {
        brain,
        system,
        tools,
        emit,
        abort,
        retry_base: RETRY_BASE,
    }
}

impl Agent<'_> {
    pub fn run(&mut self, prompt: Vec<UserContent>) -> Result<Finished, Failure> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Failure::Model(format!("runtime: {e}")))?;
        let window = self.brain.model.spec().and_then(|s| s.context_window);
        let mut history = vec![Arc::new(Message::User { content: prompt })];
        let mut done = Finished::default();
        let mut retries = 0;
        let mut compacted = false;
        loop {
            (self.emit)(json!({ "type": "turn_start" }));
            let reply = match runtime.block_on(self.ask(&history)) {
                Ok(reply) => reply,
                Err(Stop::Aborted) => return Err(Failure::Aborted),
                Err(Stop::Provider(error)) => {
                    let text = error.to_string();
                    if !compacted && is_overflow(&error, &text) {
                        compacted = true;
                        history = self
                            .compact(&runtime, &history)?
                            .ok_or(Failure::Model(text))?;
                        continue;
                    }
                    if retries < MAX_RETRIES && is_worth_retrying(&error, &text) {
                        retries += 1;
                        let wait = self.retry_base * 2u32.pow(retries - 1);
                        (self.emit)(json!({
                            "type": "auto_retry_start",
                            "attempt": retries,
                            "maxAttempts": MAX_RETRIES,
                            "delayMs": wait.as_millis() as u64,
                            "errorMessage": text,
                        }));
                        self.wait(wait)?;
                        continue;
                    }
                    return Err(Failure::Model(text));
                }
            };
            retries = 0;
            done.turns += 1;
            done.input_tokens += reply.usage.input_tokens.unwrap_or(0);
            done.output_tokens += reply.usage.output_tokens.unwrap_or(0);
            done.cost += reply.usage.cost.as_ref().map_or(0.0, |c| c.total);
            done.text = AssistantContent::concat_text(&reply.choice);

            let finish = reply.finish_reason();
            let calls: Vec<_> = reply
                .choice
                .iter()
                .filter_map(AssistantContent::as_tool_call)
                .cloned()
                .collect();
            if calls.is_empty() {
                if finish == Some(FinishReason::ContentFilter) {
                    return Err(Failure::Model(
                        "The provider's content filter stopped the answer.".into(),
                    ));
                }
                (self.emit)(json!({ "type": "turn_end" }));
                return Ok(done);
            }
            let used = reply.usage.total_tokens;
            history.push(Arc::new(Message::Assistant(
                AssistantMessage::new(reply.choice.clone())
                    .with_origin(reply.origin.clone())
                    .with_stop(reply.stop()),
            )));
            let outputs = self.run_tools(&calls, finish == Some(FinishReason::Length));
            if self.abort.is_aborted() {
                return Err(Failure::Aborted);
            }
            let content = calls
                .iter()
                .zip(outputs)
                .map(|(call, out)| {
                    let mut result = call.result(tool_content(&out));
                    result.is_error = out.is_error;
                    UserContent::ToolResult(result)
                })
                .collect();
            history.push(Arc::new(Message::User { content }));
            (self.emit)(json!({ "type": "turn_end" }));

            let limit = window.map(|w| u64::from(w).saturating_sub(RESERVE_TOKENS));
            if used.zip(limit).is_some_and(|(used, limit)| used > limit) {
                if let Some(shorter) = self.compact(&runtime, &history)? {
                    history = shorter;
                }
            }
        }
    }

    fn request(&self, history: &[Arc<Message>]) -> CompletionRequest {
        let mut messages = vec![Arc::new(Message::System {
            content: self.system.to_string(),
        })];
        messages.extend(history.iter().cloned());
        let mut request = CompletionRequest::new(Message::user(""))
            .tools(self.tools.definitions())
            .max_tokens(self.brain.max_tokens)
            .accept_unknown_finish_reasons(true);
        request.chat_history = messages;
        if let Some(effort) = self.brain.effort {
            let mut options = GenerationOptions::default().reasoning(effort);
            options.on_unsupported = Some(OnUnsupported::Ignore);
            request = request.options(options);
        }
        request
    }

    async fn ask(&self, history: &[Arc<Message>]) -> Result<CompletionResponse, Stop> {
        let mut stream = self.brain.model.stream(self.request(history))?;
        loop {
            // The caller's signal is a flag, so it is looked at between waits.
            let next = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;
            if self.abort.is_aborted() {
                return Err(Stop::Aborted);
            }
            match next {
                Err(_) => {}
                Ok(None) => break,
                Ok(Some(item)) => {
                    if let Item::Event(event) = item? {
                        self.report(&event);
                    }
                }
            }
        }
        Ok(stream.finish().await?)
    }

    fn report(&self, event: &StreamEvent) {
        let part = event.part().index();
        let (kind, delta) = match event {
            StreamEvent::Text { text, .. } => ("text_delta", Some(text)),
            StreamEvent::Reasoning { text, .. } => ("thinking_delta", Some(text)),
            StreamEvent::Arguments { json, .. } => ("toolcall_delta", Some(json)),
            StreamEvent::Start { kind, .. } => match kind {
                PartKind::Text => ("text_start", None),
                PartKind::ToolCall => ("toolcall_start", None),
                _ => ("thinking_start", None),
            },
            StreamEvent::End { .. } => return,
        };
        let mut update = json!({ "type": kind, "contentIndex": part });
        if let Some(delta) = delta {
            update["delta"] = json!(delta);
        }
        (self.emit)(json!({ "type": "message_update", "assistantMessageEvent": update }));
    }

    fn run_tools(
        &mut self,
        calls: &[rig_core::message::ToolCall],
        truncated: bool,
    ) -> Vec<CallOutput> {
        let batch: Vec<Call> = calls
            .iter()
            .map(|c| Call {
                id: c.id.wire().into_owned(),
                name: c.function.name.as_str().to_string(),
                args: Value::Object(c.function.arguments.clone()),
            })
            .collect();
        let emit = self.emit;
        for call in &batch {
            emit(json!({
                "type": "tool_execution_start",
                "toolCallId": call.id,
                "toolName": call.name,
                "args": call.args,
            }));
        }
        let ended = |call: &Call, is_error: bool| {
            emit(json!({
                "type": "tool_execution_end",
                "toolCallId": call.id,
                "toolName": call.name,
                "isError": is_error,
            }));
        };
        // Cut-off or unreadable arguments may parse and still be incomplete:
        // never run them.
        let refusal = |i: usize| {
            let name = &batch[i].name;
            if truncated {
                Some(format!("Tool call \"{name}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments."))
            } else {
                calls[i].function.invalid_arguments.as_ref().map(|raw| {
                    format!("Invalid arguments for tool \"{name}\": not a JSON object: {raw}")
                })
            }
        };
        let refused: Vec<Option<String>> = (0..batch.len()).map(refusal).collect();
        let runnable: Vec<Call> = batch
            .iter()
            .zip(&refused)
            .filter(|(_, refused)| refused.is_none())
            .map(|(call, _)| call.clone())
            .collect();
        let mut ran = self
            .tools
            .run_batch(
                &runnable,
                &|call| {
                    emit(json!({
                        "type": "tool_execution_update",
                        "toolCallId": call.id,
                        "toolName": call.name,
                    }));
                },
                &ended,
            )
            .into_iter();
        batch
            .iter()
            .zip(refused)
            .map(|(call, refused)| match refused {
                Some(why) => {
                    ended(call, true);
                    CallOutput::error(why)
                }
                None => ran.next().unwrap_or_default(),
            })
            .collect()
    }

    fn wait(&self, wait: Duration) -> Result<(), Failure> {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if self.abort.is_aborted() {
                return Err(Failure::Aborted);
            }
            std::thread::sleep(Duration::from_millis(50).min(wait));
        }
        Ok(())
    }

    /// Replace the older part of the conversation with a summary the model
    /// writes. `None` when there is nothing older to replace.
    fn compact(
        &self,
        runtime: &tokio::runtime::Runtime,
        history: &[Arc<Message>],
    ) -> Result<Option<Vec<Arc<Message>>>, Failure> {
        let Some((from, to)) = older_part(history) else {
            return Ok(None);
        };
        (self.emit)(json!({ "type": "compaction_start" }));
        let text = format!(
            "<conversation>\n{}\n</conversation>\n\n{SUMMARY_PROMPT}",
            serialize(&history[from..to])
        );
        let request = CompletionRequest::new(text)
            .preamble(SUMMARY_SYSTEM)
            .max_tokens(self.brain.max_tokens);
        let failed = |why: String| Failure::Model(format!("Summarization failed: {why}"));
        let reply = runtime
            .block_on(async {
                let mut call = Box::pin(self.brain.model.call(request));
                loop {
                    let tick = tokio::time::timeout(Duration::from_millis(100), &mut call).await;
                    if self.abort.is_aborted() {
                        return Err(Stop::Aborted);
                    }
                    if let Ok(reply) = tick {
                        return Ok(reply?);
                    }
                }
            })
            .map_err(|stop| match stop {
                Stop::Aborted => Failure::Aborted,
                Stop::Provider(e) => failed(e.to_string()),
            })?;
        let summary = AssistantContent::concat_text(&reply.choice);
        if reply.finish_reason() == Some(FinishReason::Length) || summary.trim().is_empty() {
            return Err(failed("the summary is incomplete".into()));
        }
        let summary = Message::user(format!(
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n{summary}\n</summary>"
        ));
        let mut out = history[..from].to_vec();
        out.push(Arc::new(summary));
        out.extend_from_slice(&history[to..]);
        (self.emit)(json!({ "type": "compaction_end" }));
        Ok(Some(out))
    }
}

enum Stop {
    Aborted,
    Provider(Box<ProviderError>),
}

impl From<ProviderError> for Stop {
    fn from(e: ProviderError) -> Self {
        Stop::Provider(Box::new(e))
    }
}

fn tool_content(out: &CallOutput) -> Vec<ToolResultContent> {
    let mut content = Vec::new();
    if !out.text.is_empty() || out.images.is_empty() {
        content.push(ToolResultContent::Text(Text::from(out.text.clone())));
    }
    content.extend(
        out.images
            .iter()
            .map(|(data, mime)| ToolResultContent::Image(image(data, mime))),
    );
    content
}

/// An inline image for a message.
pub fn image(data: &str, mime: &str) -> Image {
    Image {
        data: DocumentSourceKind::Base64(data.to_string()),
        media_type: Some(match mime {
            "image/jpeg" => ImageMediaType::JPEG,
            "image/gif" => ImageMediaType::GIF,
            "image/webp" => ImageMediaType::WEBP,
            _ => ImageMediaType::PNG,
        }),
        ..Image::default()
    }
}

/// The request is too long for the model. A 429 never is, though "too many
/// tokens per minute" reads like it.
fn is_overflow(error: &ProviderError, text: &str) -> bool {
    let status = error.provider_response_status().map(|s| s.as_u16());
    if status == Some(413) {
        return true;
    }
    let text = text.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| text.contains(w));
    status != Some(429)
        && !any(&["rate limit", "too many requests"])
        && any(&[
            "prompt is too long",
            "prompt too long",
            "prompt exceeds max length",
            "request_too_large",
            "input is too long",
            "context window",
            "context length",
            "context_length",
            "context size",
            "context_window",
            "input token count",
            "maximum prompt length",
            "reduce the length of the messages",
            "maximum allowed input length",
            "exceeded model token limit",
            "range of input length should be",
            "decoded body exceeds",
            "too many tokens",
            "token limit exceeded",
        ])
}

/// Rig's own verdict (transport, 408, 425, 429, 5xx), widened by an error the
/// provider sent inside a stream, and narrowed by an exhausted quota, which is
/// sent as a 429 but does not pass in seconds.
fn is_worth_retrying(error: &ProviderError, text: &str) -> bool {
    let text = text.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| text.contains(w));
    let exhausted = any(&[
        "usagelimiterror",
        "usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ]);
    let in_stream = error.provider_response_status().is_none()
        && any(&[
            "overloaded",
            "server_busy",
            "currently busy",
            "high demand",
            "at capacity",
            "rate limit",
            "rate_limit",
            "temporarily unavailable",
            "service unavailable",
            "server error",
            "server_error",
            "internal error",
            "api_error",
            "provider returned error",
            "stream was interrupted",
            "timed out",
        ]);
    !exhausted && (error.is_retryable() || in_stream)
}

fn size(message: &Message) -> usize {
    match message {
        Message::System { content } => content.len(),
        Message::User { content } => content
            .iter()
            .map(|c| match c {
                UserContent::Text(t) => t.text.len(),
                UserContent::ToolResult(r) => r
                    .content
                    .iter()
                    .map(|c| c.as_text().map_or(IMAGE_CHARS, str::len))
                    .sum(),
                _ => IMAGE_CHARS,
            })
            .sum(),
        Message::Assistant(m) => m
            .content
            .iter()
            .map(|c| match c {
                AssistantContent::Text(t) => t.text.len(),
                AssistantContent::Reasoning(r) => r.text.len(),
                AssistantContent::ToolCall(c) => Value::Object(c.function.arguments.clone())
                    .to_string()
                    .len(),
                _ => 0,
            })
            .sum(),
    }
}

/// The span to summarise: everything before the recent messages worth keeping,
/// less the opening request when it is small enough to keep as it was. A cut
/// falls before an assistant message, never between a call and its result.
fn older_part(history: &[Arc<Message>]) -> Option<(usize, usize)> {
    let budget = KEEP_RECENT_TOKENS * 4;
    let mut kept = 0;
    let mut to = history.len();
    for (i, message) in history.iter().enumerate().rev() {
        kept += size(message);
        if kept > budget {
            break;
        }
        if matches!(&**message, Message::Assistant(_)) {
            to = i;
        }
    }
    let from = usize::from(history.first().is_some_and(|m| size(m) <= budget));
    (from < to).then_some((from, to))
}

/// The conversation as text, so the summariser does not answer it.
fn serialize(messages: &[Arc<Message>]) -> String {
    let mut parts = Vec::new();
    for message in messages {
        match &**message {
            Message::System { .. } => {}
            Message::User { content } => {
                for c in content {
                    match c {
                        UserContent::Text(t) => parts.push(format!("[User]: {}", t.text)),
                        UserContent::ToolResult(r) => {
                            let text: Vec<&str> =
                                r.content.iter().filter_map(|c| c.as_text()).collect();
                            parts.push(format!("[Tool result]: {}", clip(&text.join("\n"))));
                        }
                        _ => {}
                    }
                }
            }
            Message::Assistant(m) => {
                let text = m.text();
                if !text.is_empty() {
                    parts.push(format!("[Assistant]: {text}"));
                }
                let calls: Vec<String> = m
                    .tool_calls()
                    .map(|c| {
                        let args: Vec<String> = c
                            .function
                            .arguments
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect();
                        format!("{}({})", c.function.name.as_str(), args.join(", "))
                    })
                    .collect();
                if !calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
        }
    }
    parts.join("\n\n")
}

fn clip(text: &str) -> String {
    let total = text.chars().count();
    if total <= TOOL_RESULT_SUMMARY_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(TOOL_RESULT_SUMMARY_CHARS).collect();
    format!(
        "{head}\n\n[... {} more characters truncated]",
        total - TOOL_RESULT_SUMMARY_CHARS
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::native::http::Client;
    use crate::native::provider::{connect, Route, Wire};
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    #[derive(Debug, Clone)]
    pub struct Seen {
        pub head: String,
        pub body: Value,
    }

    /// A provider that gives `replies` in order, then stops answering.
    pub fn provider(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (status, reply) in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let mut from = BufReader::new(socket.try_clone().unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if from.read_line(&mut head).unwrap() == 0 {
                        return;
                    }
                }
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, v)| v.trim().parse().unwrap());
                let mut body = vec![0; length];
                from.read_exact(&mut body).unwrap();
                let body = serde_json::from_slice(&body).unwrap();
                log.lock().unwrap().push(Seen { head, body });
                let kind = if reply.starts_with('{') {
                    "application/json"
                } else {
                    "text/event-stream"
                };
                write!(
                    socket,
                    "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });
        (url, seen)
    }

    fn sse(events: &[Value]) -> (u16, String) {
        let body = events.iter().map(|e| {
            let name = e["type"].as_str().map(|t| format!("event: {t}\n"));
            format!("{}data: {e}\n\n", name.unwrap_or_default())
        });
        (200, body.collect())
    }

    pub fn chat(delta: Value, finish: &str) -> (u16, String) {
        let (status, mut body) = sse(&[
            json!({"id":"r","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
            json!({"id":"r","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
        ]);
        body.push_str("data: [DONE]\n\n");
        (status, body)
    }

    fn answer(text: &str) -> (u16, String) {
        chat(json!({"role":"assistant","content":text}), "stop")
    }

    fn call(id: &str, name: &str, args: &str) -> Value {
        json!({"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": args}})
    }

    fn calls(calls: Vec<Value>, finish: &str) -> (u16, String) {
        chat(json!({"role":"assistant","tool_calls":calls}), finish)
    }

    fn brain(wire: Wire, base_url: String) -> Brain {
        let provider = match wire {
            Wire::Anthropic => "anthropic",
            Wire::Google => "google",
            Wire::Responses => "openai",
            Wire::Chat => "openai-compatible",
        };
        let route = Route { wire, base_url };
        connect(
            provider,
            "test-model",
            "sk-test",
            &route,
            Client::new().unwrap(),
        )
    }

    struct Ran {
        result: Result<Finished, Failure>,
        events: Vec<Value>,
    }

    impl Ran {
        fn types(&self) -> Vec<&str> {
            let mut out: Vec<&str> = Vec::new();
            for e in &self.events {
                let ty = e["assistantMessageEvent"]["type"].as_str();
                let ty = ty.or(e["type"].as_str()).unwrap();
                if out.last() != Some(&ty) {
                    out.push(ty);
                }
            }
            out
        }
    }

    fn turn(brain: &Brain, mut tools: Tools, abort: &AbortSignal, prompt: &str) -> Ran {
        let events = Mutex::new(Vec::new());
        let emit = |e: Value| events.lock().unwrap().push(e);
        let mut agent = new(brain, "Be brief.", &mut tools, &emit, abort);
        agent.retry_base = Duration::from_millis(1);
        let result = agent.run(vec![UserContent::text(prompt)]);
        Ran {
            result,
            events: events.into_inner().unwrap(),
        }
    }

    fn local_tools(dir: &std::path::Path) -> Tools {
        let mut env = BTreeMap::new();
        for key in ["PATH", "SystemRoot", "ProgramFiles"] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_string(), value);
            }
        }
        Tools::from_env(env, dir, AbortSignal::new())
    }

    #[test]
    fn runs_the_tools_a_model_asks_for_then_returns_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        let (url, seen) = provider(vec![
            calls(
                vec![call("c1", "read", r#"{"path":"a.txt"}"#), {
                    let mut c = call("c2", "nope", "{}");
                    c["index"] = json!(1);
                    c
                }],
                "tool_calls",
            ),
            answer("It says alpha."),
        ]);
        let ran = turn(
            &brain(Wire::Chat, url),
            local_tools(dir.path()),
            &AbortSignal::new(),
            "Read a.txt",
        );
        let done = ran.result.clone().unwrap();
        assert_eq!(done.text, "It says alpha.");
        assert_eq!(
            (done.turns, done.input_tokens, done.output_tokens),
            (2, 20, 10)
        );
        let types = ran.types();
        assert_eq!(types.first(), Some(&"turn_start"));
        assert_eq!(types.last(), Some(&"turn_end"));
        assert!(types.contains(&"tool_execution_start"));
        let ends: Vec<_> = ran
            .events
            .iter()
            .filter(|e| e["type"] == "tool_execution_end")
            .map(|e| {
                (
                    e["toolName"].as_str().unwrap(),
                    e["isError"].as_bool().unwrap(),
                )
            })
            .collect();
        assert!(ends.contains(&("read", false)) && ends.contains(&("nope", true)));

        let seen = seen.lock().unwrap();
        let head = seen[0].head.to_lowercase();
        assert!(head.starts_with("post /chat/completions "), "{head}");
        assert!(head.contains("authorization: bearer sk-test"));
        assert!(head.contains("x-title: phantomyard's phantombot"));
        assert_eq!(
            seen[0].body["messages"][0]["content"][0]["text"],
            "Be brief."
        );
        assert_eq!(seen[0].body["tools"].as_array().unwrap().len(), 4);
        // An unknown model is not told how hard to think.
        assert!(seen[0].body.get("reasoning_effort").is_none());
        let sent = seen[1].body["messages"].to_string();
        assert!(
            sent.contains("alpha") && sent.contains("Tool nope not found"),
            "{sent}"
        );
    }

    #[test]
    fn answers_over_every_wire() {
        let anthropic = sse(&[
            json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"x","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]);
        let item = json!({"type":"message","id":"i","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Hello","annotations":[]}]});
        let response = |status: &str, output: Value| json!({"id":"r","object":"response","created_at":1,"status":status,"model":"x","output":output,"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}});
        let responses = sse(&[
            json!({"type":"response.created","sequence_number":0,"response":response("in_progress", json!([]))}),
            json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"i","status":"in_progress","role":"assistant","content":[]}}),
            json!({"type":"response.content_part.added","sequence_number":2,"item_id":"i","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
            json!({"type":"response.output_text.delta","sequence_number":3,"item_id":"i","output_index":0,"content_index":0,"delta":"Hello"}),
            json!({"type":"response.output_item.done","sequence_number":4,"output_index":0,"item":item}),
            json!({"type":"response.completed","sequence_number":5,"response":response("completed", json!([item]))}),
        ]);
        let google = sse(&[
            json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"Hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5},"modelVersion":"x"}),
        ]);
        for (wire, reply, path, auth) in [
            (
                Wire::Anthropic,
                anthropic,
                "post /v1/messages ",
                "x-api-key: sk-test",
            ),
            (
                Wire::Responses,
                responses,
                "post /responses ",
                "authorization: bearer sk-test",
            ),
            (
                Wire::Google,
                google,
                "post /v1beta/models/test-model:streamgeneratecontent",
                "x-goog-api-key: sk-test",
            ),
        ] {
            let (mut url, seen) = provider(vec![reply]);
            if wire == Wire::Google {
                url.push_str("/v1beta");
            }
            let tools = Tools::none(AbortSignal::new());
            let ran = turn(&brain(wire, url), tools, &AbortSignal::new(), "Hi");
            assert_eq!(
                ran.result.clone().map(|d| d.text),
                Ok("Hello".into()),
                "{wire:?}"
            );
            assert!(ran.types().contains(&"text_delta"), "{wire:?}");
            let head = seen.lock().unwrap()[0].head.to_lowercase();
            assert!(
                head.starts_with(path) && head.contains(auth),
                "{wire:?} {head}"
            );
        }
    }

    #[test]
    fn retries_a_busy_provider_but_not_an_empty_wallet() {
        let error =
            |status, message: &str| (status, json!({"error": {"message": message}}).to_string());
        let (url, seen) = provider(vec![error(503, "overloaded"), answer("ok")]);
        let none = || Tools::none(AbortSignal::new());
        let ran = turn(&brain(Wire::Chat, url), none(), &AbortSignal::new(), "Hi");
        assert_eq!(ran.result.clone().unwrap().text, "ok");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(ran.types().contains(&"auto_retry_start"));

        let (url, seen) = provider(vec![error(429, "insufficient_quota"), answer("no")]);
        let ran = turn(&brain(Wire::Chat, url), none(), &AbortSignal::new(), "Hi");
        assert!(matches!(&ran.result, Err(Failure::Model(e)) if e.contains("insufficient_quota")));
        assert_eq!(seen.lock().unwrap().len(), 1);
        // No completion marker: the harness must not take this for an answer.
        assert!(!ran.types().contains(&"turn_end"));

        let (url, seen) = provider(vec![error(500, "boom"); 5]);
        let ran = turn(&brain(Wire::Chat, url), none(), &AbortSignal::new(), "Hi");
        assert!(ran.result.is_err());
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_cut_off_call_is_never_run() {
        let dir = tempfile::tempdir().unwrap();
        let args = r#"{"path":"b.txt","content":"half"}"#;
        let (url, seen) = provider(vec![
            calls(vec![call("c1", "write", args)], "length"),
            answer("ok"),
        ]);
        let ran = turn(
            &brain(Wire::Chat, url),
            local_tools(dir.path()),
            &AbortSignal::new(),
            "Write b.txt",
        );
        assert!(ran.result.is_ok(), "{:?}", ran.result);
        assert!(!dir.path().join("b.txt").exists());
        let sent = seen.lock().unwrap()[1].body["messages"].to_string();
        assert!(sent.contains("hit the output token limit"), "{sent}");
    }

    #[test]
    fn a_conversation_too_long_for_the_model_is_summarised_once() {
        let dir = tempfile::tempdir().unwrap();
        // Two results that together pass what is kept word for word.
        let line = "y".repeat(99) + "\n";
        std::fs::write(dir.path().join("big.txt"), line.repeat(490)).unwrap();
        let read = || {
            calls(
                vec![call("c1", "read", r#"{"path":"big.txt"}"#)],
                "tool_calls",
            )
        };
        let too_long = (
            400,
            json!({"error": {"message": "This model's maximum context length is 1000 tokens"}})
                .to_string(),
        );
        let summary = json!({"id":"s","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"## Goal\nRead."},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
        let (url, seen) = provider(vec![
            read(),
            read(),
            too_long.clone(),
            (200, summary),
            answer("Done."),
        ]);
        let ran = turn(
            &brain(Wire::Chat, url),
            local_tools(dir.path()),
            &AbortSignal::new(),
            "Read it twice",
        );
        assert_eq!(ran.result.clone().map(|d| d.text), Ok("Done.".into()));
        assert!(ran.types().contains(&"compaction_end"));
        let seen = seen.lock().unwrap();
        let last = &seen[4].body["messages"];
        // System, the request as it was joined with the summary, then the
        // latest call and its result.
        assert_eq!(last.as_array().unwrap().len(), 4);
        assert!(last.to_string().contains("Read it twice"));
        assert!(last
            .to_string()
            .contains("compacted into the following summary"));
        assert!(last.to_string().len() < seen[2].body["messages"].to_string().len());
    }

    #[test]
    fn a_tokens_per_minute_limit_is_a_retry_not_an_overflow() {
        let limited = ProviderError::from_http_response(
            http_status(429),
            r#"{"error":{"message":"Too many tokens per minute"}}"#,
        );
        let text = limited.to_string();
        assert!(!is_overflow(&limited, &text) && is_worth_retrying(&limited, &text));
        let long = ProviderError::from_http_response(http_status(400), "prompt is too long");
        let text = long.to_string();
        assert!(is_overflow(&long, &text) && !is_worth_retrying(&long, &text));
    }

    fn http_status(code: u16) -> rig_core::http_client::StatusCode {
        rig_core::http_client::StatusCode::from_u16(code).unwrap()
    }

    #[test]
    fn stops_when_told_to_while_the_model_is_silent() {
        // Accepts the connection and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let abort = AbortSignal::new();
        let stop = abort.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stop.abort();
        });
        let started = Instant::now();
        let ran = turn(
            &brain(Wire::Chat, url),
            Tools::none(AbortSignal::new()),
            &abort,
            "Hi",
        );
        assert_eq!(ran.result, Err(Failure::Aborted));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_sandboxed_turn_has_two_tools_and_no_way_round_them() {
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(64);
        let with = |session: String| {
            let env = BTreeMap::from([("PHANTOMBOT_SECURITY_SESSION".to_string(), session)]);
            Tools::from_env(env, dir.path(), AbortSignal::new())
        };
        let good = json!({"url": "http://127.0.0.1:9/operation", "token": token}).to_string();
        let mut tools = with(good);
        let names: Vec<_> = tools
            .definitions()
            .iter()
            .map(|t| t.name.as_str().to_string())
            .collect();
        assert_eq!(names, ["sandbox", "broker"]);
        let attempt = Call {
            id: "1".into(),
            name: "bash".into(),
            args: json!({"command": "touch escaped"}),
        };
        let quiet = |_: &Call| {};
        let out = tools.run_batch(std::slice::from_ref(&attempt), &quiet, &|_, _| {});
        assert!(out[0].is_error && out[0].text.contains("outside the sandbox"));

        // A session that does not parse is no session, not a free one.
        let mut broken = with("not json".into());
        assert!(broken.definitions().is_empty());
        let out = broken.run_batch(&[attempt], &quiet, &|_, _| {});
        assert!(out[0].is_error);
        assert!(!dir.path().join("escaped").exists());
    }
}

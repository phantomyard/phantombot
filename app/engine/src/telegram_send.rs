//! `HttpTelegramTransport.sendMessage` / `sendVoice`
//! (src/channels/telegram/transport.ts) — the two outbound control calls
//! `phantombot notify` needs, without the long-poll listener.
//!
//! Semantics kept from TS: an HTTP 400 on the HTML send retries once as plain
//! text; any other non-OK answer is logged and swallowed (the promise
//! resolves). Only a transport failure (the fetch itself throwing) is an
//! `Err`. The raw HTTP is the `TelegramHttp` seam.

use std::time::Duration;

use serde_json::{json, Value};

use crate::channels::commands::BotCommand;
use crate::channels::telegram_format::markdown_to_telegram_html;
use crate::log::{self, Level};
use crate::memory::embed::encode_uri_component;
use crate::version::VERSION;

pub const TELEGRAM_CONTROL_TIMEOUT_MS: u64 = 30_000;
pub const TELEGRAM_DOWNLOAD_TIMEOUT_MS: u64 = 120_000;

/// Install the process-wide rustls provider once (reqwest is built with
/// `rustls-no-provider`).
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// One outbound request body.
#[derive(Debug, Clone, PartialEq)]
pub enum TelegramBody {
    Json(Value),
    /// multipart/form-data: text fields, then one file part.
    Multipart {
        fields: Vec<(String, String)>,
        file_field: String,
        file_name: String,
        file_mime: String,
        file: Vec<u8>,
    },
}

/// A completed Bot API exchange, whatever its status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelegramResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl From<u16> for TelegramResponse {
    fn from(status: u16) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }
}

/// `fetch` for the Bot API. `Err` when the request threw; its text never holds
/// the URL, which carries the bot token.
pub trait TelegramHttp {
    fn post(
        &self,
        url: &str,
        body: &TelegramBody,
        timeout: Duration,
    ) -> Result<TelegramResponse, String>;
    fn get(&self, url: &str, timeout: Duration) -> Result<TelegramResponse, String>;
}

/// The real fetcher.
pub struct ReqwestTelegramHttp;

pub(crate) const BOUNDARY: &str = "----phantombot-notify-7c1f0e2b";

pub(crate) fn multipart_bytes(
    fields: &[(String, String)],
    file_field: &str,
    file_name: &str,
    file_mime: &str,
    file: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in fields {
        out.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    out.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{file_name}\"\r\nContent-Type: {file_mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(file);
    out.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    out
}

impl ReqwestTelegramHttp {
    fn send(
        timeout: Duration,
        request: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<TelegramResponse, String> {
        ensure_crypto_provider();
        let error = |e: reqwest::Error| e.without_url().to_string();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(async {
                let client = reqwest::Client::builder()
                    .timeout(timeout)
                    .user_agent(format!("phantombot/{VERSION}"))
                    .build()
                    .map_err(error)?;
                let res = request(&client).send().await.map_err(error)?;
                let status = res.status().as_u16();
                let content_type = res
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                Ok(TelegramResponse {
                    status,
                    content_type,
                    body: res.bytes().await.map_err(error)?.to_vec(),
                })
            })
    }
}

impl TelegramHttp for ReqwestTelegramHttp {
    fn post(
        &self,
        url: &str,
        body: &TelegramBody,
        timeout: Duration,
    ) -> Result<TelegramResponse, String> {
        let (content_type, bytes) = match body {
            TelegramBody::Json(v) => (
                "application/json".to_string(),
                serde_json::to_vec(v).map_err(|e| e.to_string())?,
            ),
            TelegramBody::Multipart {
                fields,
                file_field,
                file_name,
                file_mime,
                file,
            } => (
                format!("multipart/form-data; boundary={BOUNDARY}"),
                multipart_bytes(fields, file_field, file_name, file_mime, file),
            ),
        };
        Self::send(timeout, |client| {
            client
                .post(url)
                .header("content-type", content_type)
                .body(bytes)
        })
    }

    fn get(&self, url: &str, timeout: Duration) -> Result<TelegramResponse, String> {
        Self::send(timeout, |client| client.get(url))
    }
}

fn ok(status: u16) -> bool {
    (200..300).contains(&status)
}

/// `Number(conversationId)` as JSON: an integer id, else `null` (NaN).
fn chat_id_json(conversation_id: &str) -> Value {
    let t = crate::js::trim(conversation_id);
    if t.is_empty() {
        return json!(0);
    }
    match t.parse::<i64>() {
        Ok(n) => json!(n),
        Err(_) => match t.parse::<f64>() {
            Ok(f) if f.is_finite() => json!(f),
            _ => Value::Null,
        },
    }
}

/// `String(Number(conversationId))`.
fn chat_id_string(conversation_id: &str) -> String {
    match chat_id_json(conversation_id) {
        Value::Null => "NaN".into(),
        v => v.to_string(),
    }
}

/// One bot token's outbound sends.
pub struct HttpTelegramSender<'a> {
    pub token: String,
    pub http: &'a dyn TelegramHttp,
}

impl HttpTelegramSender<'_> {
    /// `sendMessage(conversationId, text)`.
    pub fn send_message(&self, conversation_id: &str, text: &str) -> Result<(), String> {
        self.send_message_recorded(conversation_id, text, |_, _| {})
    }

    /// `sendMessage` with `setOutboundRecorder`: `sent` gets the new message's
    /// id and the text it carries, so a later reaction can name what it is about.
    pub fn send_message_recorded(
        &self,
        conversation_id: &str,
        text: &str,
        sent: impl FnOnce(&str, &str),
    ) -> Result<(), String> {
        let chat_id = chat_id_json(conversation_id);
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token);
        // Telegram caps at 4096; ~3500 source chars leaves headroom for tags.
        let safe = if text.encode_utf16().count() > 3500 {
            format!("{}\n…[truncated]", crate::audio::utf16_prefix(text, 3500))
        } else {
            text.to_string()
        };
        let html = markdown_to_telegram_html(&safe);
        let timeout = Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS);
        let res = self.http.post(
            &url,
            &TelegramBody::Json(json!({ "chat_id": chat_id, "text": html, "parse_mode": "HTML" })),
            timeout,
        )?;
        let status = res.status;
        if ok(status) {
            record_sent(&res, &safe, sent);
            return Ok(());
        }
        if status == 400 {
            log::emit(
                Level::Warn,
                "telegram: HTML sendMessage rejected, falling back to plain text",
                &[
                    ("chatId", chat_id.clone()),
                    ("status", json!(status)),
                    ("htmlPreview", json!(crate::audio::utf16_prefix(&html, 200))),
                ],
            );
            let fallback = self.http.post(
                &url,
                &TelegramBody::Json(json!({ "chat_id": chat_id, "text": safe })),
                timeout,
            )?;
            if ok(fallback.status) {
                record_sent(&fallback, &safe, sent);
            } else {
                log::emit(
                    Level::Warn,
                    "telegram: plain-text fallback also failed",
                    &[("chatId", chat_id), ("status", json!(fallback.status))],
                );
            }
            return Ok(());
        }
        log::emit(
            Level::Warn,
            "telegram: sendMessage non-OK",
            &[("chatId", chat_id), ("status", json!(status))],
        );
        Ok(())
    }

    /// `sendVoice(conversationId, audio, mime)`: WAV goes out as `sendAudio`.
    pub fn send_voice(
        &self,
        conversation_id: &str,
        audio: &[u8],
        mime: &str,
    ) -> Result<(), String> {
        let wav = mime == "audio/wav" || mime == "audio/x-wav";
        let file_name = match mime {
            "audio/mpeg" => "voice.mp3",
            "audio/mp4" | "audio/x-m4a" => "voice.m4a",
            _ if wav => "voice.wav",
            _ => "voice.ogg",
        };
        let method = if wav { "sendAudio" } else { "sendVoice" };
        let url = format!("https://api.telegram.org/bot{}/{method}", self.token);
        let res = self.http.post(
            &url,
            &TelegramBody::Multipart {
                fields: vec![("chat_id".into(), chat_id_string(conversation_id))],
                file_field: if wav { "audio" } else { "voice" }.into(),
                file_name: file_name.into(),
                file_mime: if mime.is_empty() { "audio/ogg" } else { mime }.into(),
                file: audio.to_vec(),
            },
            Duration::from_millis(TELEGRAM_DOWNLOAD_TIMEOUT_MS),
        )?;
        let status = res.status;
        if !ok(status) {
            log::emit(
                Level::Warn,
                "telegram: sendVoice non-OK",
                &[
                    ("chatId", chat_id_json(conversation_id)),
                    ("status", json!(status)),
                ],
            );
        }
        Ok(())
    }

    /// `sendTyping` / `sendRecording`. Best effort: the dots are a courtesy.
    pub fn send_chat_action(&self, conversation_id: &str, action: &str) {
        let _ = self.http.post(
            &format!("https://api.telegram.org/bot{}/sendChatAction", self.token),
            &TelegramBody::Json(json!({
                "chat_id": chat_id_json(conversation_id),
                "action": action,
            })),
            Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS),
        );
    }

    /// `setMyCommands`: replaces the `/` menu, including commands left in it by
    /// hand that nothing answers.
    pub fn set_my_commands(&self, commands: &[BotCommand]) -> Result<(), String> {
        let commands: Vec<Value> = commands
            .iter()
            .map(|c| json!({ "command": c.command, "description": c.description }))
            .collect();
        let res = self.http.post(
            &format!("https://api.telegram.org/bot{}/setMyCommands", self.token),
            &TelegramBody::Json(json!({ "commands": commands })),
            Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS),
        )?;
        if ok(res.status) {
            Ok(())
        } else {
            Err(format!("HTTP {}", res.status))
        }
    }

    /// `downloadFile(fileId)`: the file and its MIME type.
    pub fn download_file(&self, file_id: &str) -> Result<(Vec<u8>, String), String> {
        let meta = self.http.get(
            &format!(
                "https://api.telegram.org/bot{}/getFile?file_id={}",
                self.token,
                encode_uri_component(file_id)
            ),
            Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS),
        )?;
        let meta: Value = serde_json::from_slice(&meta.body).map_err(|e| e.to_string())?;
        let path = meta["result"]["file_path"].as_str().unwrap_or("");
        if meta["ok"] != json!(true) || path.is_empty() {
            return Err(format!("getFile failed for {file_id}"));
        }
        let file = self.http.get(
            &format!("https://api.telegram.org/file/bot{}/{path}", self.token),
            Duration::from_millis(TELEGRAM_DOWNLOAD_TIMEOUT_MS),
        )?;
        if !ok(file.status) {
            return Err(format!("HTTP {}", file.status));
        }
        let mime = file
            .content_type
            .unwrap_or_else(|| guess_mime_from_path(path).to_string());
        Ok((file.body, mime))
    }
}

/// Hands `sent` the message id. An odd body only means a reaction to this
/// message arrives without its text.
fn record_sent(res: &TelegramResponse, text: &str, sent: impl FnOnce(&str, &str)) {
    let body: Value = serde_json::from_slice(&res.body).unwrap_or_default();
    if let Some(id) = body["result"]["message_id"].as_i64() {
        sent(&id.to_string(), text);
    }
}

fn guess_mime_from_path(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        _ => "audio/ogg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        statuses: RefCell<Vec<Result<u16, String>>>,
        calls: RefCell<Vec<(String, TelegramBody)>>,
    }

    impl Fake {
        fn new(statuses: Vec<Result<u16, String>>) -> Self {
            Self {
                statuses: RefCell::new(statuses),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl TelegramHttp for Fake {
        fn post(
            &self,
            url: &str,
            body: &TelegramBody,
            _t: Duration,
        ) -> Result<TelegramResponse, String> {
            self.calls
                .borrow_mut()
                .push((url.to_string(), body.clone()));
            self.statuses.borrow_mut().remove(0).map(Into::into)
        }
        fn get(&self, _: &str, _: Duration) -> Result<TelegramResponse, String> {
            unreachable!("only posts here")
        }
    }

    #[test]
    fn send_message_posts_html_with_a_numeric_chat_id() {
        let http = Fake::new(vec![Ok(200)]);
        let s = HttpTelegramSender {
            token: "T".into(),
            http: &http,
        };
        s.send_message("-100123", "**hi**").unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://api.telegram.org/botT/sendMessage");
        let TelegramBody::Json(b) = &calls[0].1 else {
            panic!()
        };
        assert_eq!(b["chat_id"], json!(-100123));
        assert_eq!(b["parse_mode"], "HTML");
        assert_eq!(b["text"], json!(markdown_to_telegram_html("**hi**")));
    }

    #[test]
    fn a_400_retries_once_as_plain_text_and_other_failures_resolve() {
        let http = Fake::new(vec![Ok(400), Ok(500)]);
        let s = HttpTelegramSender {
            token: "T".into(),
            http: &http,
        };
        assert!(s.send_message("5", "a <b").is_ok());
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 2);
        let TelegramBody::Json(b) = &calls[1].1 else {
            panic!()
        };
        assert_eq!(b, &json!({ "chat_id": 5, "text": "a <b" }));
        drop(calls);
        let http = Fake::new(vec![Ok(403)]);
        let s = HttpTelegramSender {
            token: "T".into(),
            http: &http,
        };
        assert!(s.send_message("5", "x").is_ok());
        assert_eq!(http.calls.borrow().len(), 1);
        let http = Fake::new(vec![Err("reset".into())]);
        let s = HttpTelegramSender {
            token: "T".into(),
            http: &http,
        };
        assert_eq!(s.send_message("5", "x").unwrap_err(), "reset");
    }

    #[test]
    fn long_text_is_truncated_at_3500_utf16_units() {
        let http = Fake::new(vec![Ok(400), Ok(200)]);
        let s = HttpTelegramSender {
            token: "T".into(),
            http: &http,
        };
        s.send_message("1", &"x".repeat(4000)).unwrap();
        let calls = http.calls.borrow();
        let TelegramBody::Json(b) = &calls[1].1 else {
            panic!()
        };
        assert_eq!(
            b["text"],
            json!(format!("{}\n…[truncated]", "x".repeat(3500)))
        );
    }

    #[test]
    fn send_voice_picks_method_field_and_file_name_by_mime() {
        for (mime, method, field, name) in [
            ("audio/ogg", "sendVoice", "voice", "voice.ogg"),
            ("audio/mpeg", "sendVoice", "voice", "voice.mp3"),
            ("audio/x-m4a", "sendVoice", "voice", "voice.m4a"),
            ("audio/wav", "sendAudio", "audio", "voice.wav"),
            ("", "sendVoice", "voice", "voice.ogg"),
        ] {
            let http = Fake::new(vec![Ok(200)]);
            let s = HttpTelegramSender {
                token: "T".into(),
                http: &http,
            };
            s.send_voice("42", b"AUD", mime).unwrap();
            let calls = http.calls.borrow();
            assert_eq!(
                calls[0].0,
                format!("https://api.telegram.org/botT/{method}")
            );
            let TelegramBody::Multipart {
                fields,
                file_field,
                file_name,
                file_mime,
                file,
            } = &calls[0].1
            else {
                panic!()
            };
            assert_eq!(fields, &vec![("chat_id".to_string(), "42".to_string())]);
            assert_eq!(file_field, field);
            assert_eq!(file_name, name);
            assert_eq!(file_mime, if mime.is_empty() { "audio/ogg" } else { mime });
            assert_eq!(file, b"AUD");
        }
    }

    #[test]
    fn multipart_body_frames_fields_and_file() {
        let b = multipart_bytes(
            &[("chat_id".into(), "7".into())],
            "voice",
            "voice.ogg",
            "audio/ogg",
            b"X",
        );
        let s = String::from_utf8(b).unwrap();
        assert!(s.starts_with(&format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n7\r\n"
        )));
        assert!(s.contains(
            "name=\"voice\"; filename=\"voice.ogg\"\r\nContent-Type: audio/ogg\r\n\r\nX\r\n"
        ));
        assert!(s.ends_with(&format!("--{BOUNDARY}--\r\n")));
    }

    /// Answers each call with the next response.
    struct Replies(RefCell<Vec<TelegramResponse>>, RefCell<Vec<String>>);

    impl Replies {
        fn new(replies: &[(u16, Option<&str>, &str)]) -> Self {
            let reply = |(status, mime, body): &(u16, Option<&str>, &str)| TelegramResponse {
                status: *status,
                content_type: mime.map(str::to_owned),
                body: body.as_bytes().to_vec(),
            };
            Self(
                RefCell::new(replies.iter().map(reply).collect()),
                RefCell::default(),
            )
        }
        fn next(&self, url: &str) -> Result<TelegramResponse, String> {
            self.1.borrow_mut().push(url.to_owned());
            Ok(self.0.borrow_mut().remove(0))
        }
        fn bot(&self) -> HttpTelegramSender<'_> {
            HttpTelegramSender {
                token: "T".into(),
                http: self,
            }
        }
    }

    impl TelegramHttp for Replies {
        fn post(
            &self,
            url: &str,
            _: &TelegramBody,
            _: Duration,
        ) -> Result<TelegramResponse, String> {
            self.next(url)
        }
        fn get(&self, url: &str, _: Duration) -> Result<TelegramResponse, String> {
            self.next(url)
        }
    }

    #[test]
    fn a_sent_message_is_recorded_by_id_even_after_the_plain_text_retry() {
        let sent = r#"{"ok":true,"result":{"message_id":77}}"#;
        let http = Replies::new(&[(400, None, ""), (200, None, sent), (200, None, "<html>")]);
        let recorded = RefCell::new(Vec::new());
        for text in ["one", "two"] {
            http.bot()
                .send_message_recorded("5", text, |id, text| {
                    recorded.borrow_mut().push((id.to_owned(), text.to_owned()));
                })
                .unwrap();
        }
        assert_eq!(*recorded.borrow(), [("77".to_owned(), "one".to_owned())]);
    }

    #[test]
    fn a_file_is_looked_up_and_then_fetched() {
        let found = r#"{"ok":true,"result":{"file_path":"music/a.mp3"}}"#;
        let http = Replies::new(&[
            (200, None, found),
            (200, None, "MP3"),
            (400, None, r#"{"ok":false}"#),
            (200, None, found),
            (404, Some("text/html"), "gone"),
        ]);
        assert_eq!(
            http.bot().download_file("a/b").unwrap(),
            (b"MP3".to_vec(), "audio/mpeg".to_owned())
        );
        assert_eq!(
            *http.1.borrow(),
            [
                "https://api.telegram.org/botT/getFile?file_id=a%2Fb",
                "https://api.telegram.org/file/botT/music/a.mp3",
            ]
        );
        assert_eq!(
            http.bot().download_file("x").unwrap_err(),
            "getFile failed for x"
        );
        assert_eq!(http.bot().download_file("x").unwrap_err(), "HTTP 404");
    }

    #[test]
    fn a_failed_request_never_names_the_token() {
        let url = "http://127.0.0.1:1/botSECRET/getFile";
        let error = ReqwestTelegramHttp
            .get(url, Duration::from_secs(5))
            .unwrap_err();
        assert!(!error.contains("SECRET"), "{error}");
    }
}

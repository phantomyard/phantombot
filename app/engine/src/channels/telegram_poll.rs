//! Telegram receive transport for the native daemon.

use std::{future::Future, time::Duration};

use futures_util::future::{select, Either};
use serde_json::Value;

use super::telegram_parse::{parse_get_updates_result, ParsedUpdates};
use crate::telegram_send::TELEGRAM_CONTROL_TIMEOUT_MS;

const ALLOWED_UPDATES: &str = "%5B%22message%22%2C%22message_reaction%22%5D";

pub struct TelegramPoll {
    client: reqwest::Client,
    base: String,
    endpoint: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PollError {
    Transport,
    Http(u16),
    InvalidResponse,
}

impl TelegramPoll {
    pub fn new(token: &str) -> Result<Self, PollError> {
        crate::telegram_send::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| PollError::Transport)?;
        let base = format!("https://api.telegram.org/bot{token}");
        Ok(Self {
            client,
            endpoint: format!("{base}/getUpdates"),
            base,
        })
    }

    /// `getMe`: this bot's `@username`, used to validate `/cmd@BotName` and
    /// strip group mentions. `Ok(None)` when Telegram refuses or the body is
    /// not a getMe answer — startup treats both as "username unknown".
    pub async fn get_me(&self) -> Result<Option<String>, PollError> {
        let response = self
            .client
            .get(format!("{}/getMe", self.base))
            .timeout(Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS))
            .send()
            .await
            .map_err(|_| PollError::Transport)?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let bytes = response.bytes().await.map_err(|_| PollError::Transport)?;
        Ok(parse_get_me(&bytes))
    }

    /// The caller owns the offset and advances it before enqueuing the batch,
    /// matching the TypeScript daemon. Cancellation drops the in-flight
    /// request, including any response body still being read.
    pub async fn get_updates(
        &self,
        offset: f64,
        timeout_secs: u32,
        shutdown: impl Future<Output = ()>,
    ) -> Result<Option<ParsedUpdates>, PollError> {
        match select(
            std::pin::pin!(shutdown),
            std::pin::pin!(self.fetch_updates(offset, timeout_secs)),
        )
        .await
        {
            Either::Left(_) => Ok(None),
            Either::Right((result, _)) => result.map(Some),
        }
    }

    /// Poll until shutdown, or once in one-shot mode. The receiver enqueues
    /// work and returns promptly so slow turns do not delay the next poll.
    /// The batch carries the offset to acknowledge before a restart command.
    pub async fn run(
        &self,
        timeout_secs: u32,
        one_shot: bool,
        shutdown: impl Future<Output = ()>,
        mut receive: impl FnMut(ParsedUpdates),
        mut report_error: impl FnMut(PollError),
    ) {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut offset = 0.0;
        loop {
            match self
                .get_updates(offset, timeout_secs, shutdown.as_mut())
                .await
            {
                Ok(Some(batch)) => {
                    offset = batch.next_offset.0;
                    receive(batch);
                }
                Ok(None) => return,
                Err(error) => {
                    report_error(error);
                    if !one_shot
                        && matches!(
                            select(
                                shutdown.as_mut(),
                                std::pin::pin!(tokio::time::sleep(Duration::from_secs(1))),
                            )
                            .await,
                            Either::Left(_)
                        )
                    {
                        return;
                    }
                }
            }
            if one_shot {
                return;
            }
        }
    }

    /// Confirm received updates before a command that restarts the daemon.
    pub async fn ack_updates(&self, offset: f64) -> Result<(), PollError> {
        self.request_updates(offset, 0, true).await.map(|_| ())
    }

    async fn fetch_updates(
        &self,
        offset: f64,
        timeout_secs: u32,
    ) -> Result<ParsedUpdates, PollError> {
        let response = self.request_updates(offset, timeout_secs, false).await?;
        let bytes = response.bytes().await.map_err(|_| PollError::Transport)?;
        parse_response(&bytes, offset)
    }

    async fn request_updates(
        &self,
        offset: f64,
        timeout_secs: u32,
        ack: bool,
    ) -> Result<reqwest::Response, PollError> {
        let deadline = if ack {
            Duration::from_millis(TELEGRAM_CONTROL_TIMEOUT_MS)
        } else {
            Duration::from_secs(u64::from(timeout_secs) + 10)
        };
        let limit = if ack { "&limit=1" } else { "" };
        let response = self
            .client
            .get(format!(
                "{}?offset={offset}&timeout={timeout_secs}&allowed_updates={ALLOWED_UPDATES}{limit}",
                self.endpoint
            ))
            .timeout(deadline)
            .send()
            .await
            .map_err(|_| PollError::Transport)?;
        if !response.status().is_success() {
            return Err(PollError::Http(response.status().as_u16()));
        }
        Ok(response)
    }
}

fn parse_get_me(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let result = value.get("result")?;
    // `telegramGetMe` requires a numeric id as well as the username.
    result.get("id").and_then(Value::as_f64)?;
    result
        .get("username")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn parse_response(body: &[u8], offset: f64) -> Result<ParsedUpdates, PollError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| PollError::InvalidResponse)?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(PollError::InvalidResponse);
    }
    let updates = match value.get("result") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(updates)) => updates,
        _ => return Err(PollError::InvalidResponse),
    };
    Ok(parse_get_updates_result(updates, offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_poll_advances_offset_even_for_unhandled_updates() {
        let poll = parse_response(br#"{"ok":true,"result":[{"update_id":42}]}"#, 40.0)
            .expect("valid Telegram response");
        assert_eq!(poll, parse_get_updates_result(&[], 43.0));
    }

    #[test]
    fn malformed_response_does_not_ack_any_updates() {
        for body in ["<html>", r#"{"ok":false}"#, r#"{"ok":true,"result":{}}"#] {
            assert_eq!(
                parse_response(body.as_bytes(), 40.0),
                Err(PollError::InvalidResponse)
            );
        }
    }

    #[test]
    fn get_me_requires_ok_username_and_numeric_id() {
        assert_eq!(
            parse_get_me(br#"{"ok":true,"result":{"id":42,"username":"kai_bot"}}"#),
            Some("kai_bot".to_string())
        );
        for body in [
            "<html>",
            r#"{"ok":false,"description":"Unauthorized"}"#,
            r#"{"ok":true,"result":{"id":42}}"#,
            r#"{"ok":true,"result":{"id":42,"username":7}}"#,
            r#"{"ok":true,"result":{"username":"kai_bot"}}"#,
        ] {
            assert_eq!(parse_get_me(body.as_bytes()), None, "{body}");
        }
    }

    #[test]
    fn loop_reuses_received_offset_and_stops_before_another_poll() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/getUpdates", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (offset, update_id) in [(0, 42), (43, 45)] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET /getUpdates?offset={offset}&")));
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = format!(r#"{{"ok":true,"result":[{{"update_id":{update_id}}}]}}"#);
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut poll = TelegramPoll::new("unused").unwrap();
        poll.endpoint = endpoint;
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let mut stop = Some(stop);
        let mut offsets = Vec::new();
        runtime.block_on(poll.run(
            0,
            false,
            async { shutdown.await.unwrap() },
            |batch| {
                offsets.push(batch.next_offset.0);
                if offsets.len() == 2 {
                    stop.take().unwrap().send(()).unwrap();
                }
            },
            |error| panic!("unexpected poll error: {error:?}"),
        ));
        server.join().unwrap();
        assert_eq!(offsets, [43.0, 46.0]);
    }

    #[test]
    fn ready_shutdown_wins_before_request() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let poll = TelegramPoll::new("unused").unwrap();
        assert_eq!(
            runtime.block_on(poll.get_updates(40.0, 30, async {})),
            Ok(None)
        );
    }
}

//! Telegram Bot API token-validation probe, with the socket-cancelling
//! timeout from `src/lib/fetchTimeout.ts` (R7).
//!
//! Port of `src/lib/telegramApi.ts` + `src/lib/fetchTimeout.ts`.
//!
//! `timeoutSignal(timeoutMs, caller)` composes a hard deadline with an
//! optional external caller abort (`AbortSignal.any([caller, deadline])`).
//! In JavaScript the deadline is an `AbortSignal.timeout` so the fetch's own
//! socket is cancelled; here the deadline is carried as an [`Instant`] plus
//! the caller [`AbortSignal`], and the transport honours it via reqwest's
//! request timeout (or, in the injected test fetcher, by reading
//! [`TimeoutSignal::remaining`]).
//!
//! `telegramGetMe` is the `phantombot telegram` TUI's "does this token work?"
//! probe. Its contract is total: every failure (network, non-JSON, Telegram
//! `ok:false`, missing fields) comes back as [`GetMeResult::Err`] with the
//! exact TypeScript wording, never a panic or a thrown error.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::js;
use crate::turn::harness::AbortSignal;
use crate::version::VERSION;

/// `GETME_TIMEOUT_MS` — a stalled call must not hang the TUI.
pub const GETME_TIMEOUT_MS: u64 = 15_000;

/// Why a [`TimeoutSignal`] aborted (`TimeoutError` vs `AbortError` in JS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    Timeout,
    Caller,
}

/// The Rust shape of `timeoutSignal(timeoutMs, caller)`.
#[derive(Debug, Clone)]
pub struct TimeoutSignal {
    deadline: Instant,
    timeout_ms: u64,
    caller: Option<AbortSignal>,
}

impl TimeoutSignal {
    /// `timeoutSignal(timeoutMs)` — no caller signal.
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_millis(timeout_ms),
            timeout_ms,
            caller: None,
        }
    }

    /// `timeoutSignal(timeoutMs, caller)` — either the timeout OR the caller
    /// cancels.
    pub fn with_caller(timeout_ms: u64, caller: AbortSignal) -> Self {
        let mut sig = Self::new(timeout_ms);
        sig.caller = Some(caller);
        sig
    }

    /// The configured budget in milliseconds.
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    /// Budget left before the deadline elapses (zero once expired).
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// `aborted` — true once the caller aborted OR the deadline passed.
    pub fn is_aborted(&self) -> bool {
        self.abort_reason().is_some()
    }

    /// Which side fired first: caller abort wins over a simultaneous timeout
    /// (AbortSignal.any rejects with whichever rejected first; a caller that
    /// aborted before the deadline is always the caller).
    pub fn abort_reason(&self) -> Option<AbortReason> {
        if self.caller.as_ref().is_some_and(|c| c.is_aborted()) {
            Some(AbortReason::Caller)
        } else if Instant::now() >= self.deadline {
            Some(AbortReason::Timeout)
        } else {
            None
        }
    }
}

/// `timeoutSignal(timeoutMs, caller?)`.
pub fn timeout_signal(timeout_ms: u64, caller: Option<&AbortSignal>) -> TimeoutSignal {
    match caller {
        Some(c) => TimeoutSignal::with_caller(timeout_ms, c.clone()),
        None => TimeoutSignal::new(timeout_ms),
    }
}

/// The successful `getMe` result: the bot's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetMeBot {
    pub username: String,
    pub first_name: Option<String>,
    pub id: i64,
}

/// `GetMeResult` — `{ ok: true, ... } | { ok: false, error }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GetMeResult {
    Ok(GetMeBot),
    Err(String),
}

impl GetMeResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, GetMeResult::Ok(_))
    }

    pub fn bot(&self) -> Option<&GetMeBot> {
        match self {
            GetMeResult::Ok(b) => Some(b),
            GetMeResult::Err(_) => None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            GetMeResult::Err(e) => Some(e),
            GetMeResult::Ok(_) => None,
        }
    }
}

/// One `getMe` HTTP GET. `Ok((status, body))` is any completed HTTP exchange;
/// `Err` is a transport failure (`network: <err>`).
pub trait GetMeFetch {
    fn get(&self, url: &str, signal: &TimeoutSignal) -> Result<(u16, String), String>;
}

/// The real fetcher: reqwest on a current-thread runtime, the same TLS stack
/// the rest of the engine uses. The request timeout is the signal's budget and
/// a User-Agent is always sent.
pub struct ReqwestGetMeFetch;

impl GetMeFetch for ReqwestGetMeFetch {
    fn get(&self, url: &str, signal: &TimeoutSignal) -> Result<(u16, String), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let budget = signal.remaining();
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(budget)
                .user_agent(format!("phantombot/{VERSION}"))
                .build()
                .map_err(|e| e.to_string())?;
            let res = client.get(url).send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let body = res.text().await.map_err(|e| e.to_string())?;
            Ok((status, body))
        })
    }
}

/// `telegramGetMe(token, fetchImpl?, signal?)`.
pub fn telegram_get_me(
    token: &str,
    fetch_impl: &dyn GetMeFetch,
    signal: Option<&AbortSignal>,
) -> GetMeResult {
    telegram_get_me_with_timeout(token, fetch_impl, GETME_TIMEOUT_MS, signal)
}

/// [`telegram_get_me`] with the timeout overridden (tests).
pub fn telegram_get_me_with_timeout(
    token: &str,
    fetch_impl: &dyn GetMeFetch,
    timeout_ms: u64,
    caller: Option<&AbortSignal>,
) -> GetMeResult {
    let signal = timeout_signal(timeout_ms, caller);
    // A caller that already aborted rejects the fetch itself in JS
    // (AbortError); model that as the transport failure branch.
    if signal.abort_reason() == Some(AbortReason::Caller) {
        return GetMeResult::Err("network: aborted".to_string());
    }
    let url = format!("https://api.telegram.org/bot{token}/getMe");
    let (status, body_text) = match fetch_impl.get(&url, &signal) {
        Ok(res) => res,
        Err(e) => return GetMeResult::Err(format!("network: {e}")),
    };
    let body: Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(_) => return GetMeResult::Err(format!("non-JSON response ({status})")),
    };
    if !js::truthy(body.get("ok")) {
        return GetMeResult::Err(error_description(&body, status));
    }
    let Some(result) = body.get("result").filter(|v| v.is_object()) else {
        return GetMeResult::Err(error_description(&body, status));
    };
    let Some(username) = result.get("username").and_then(Value::as_str) else {
        return GetMeResult::Err(error_description(&body, status));
    };
    let Some(id) = result.get("id").and_then(Value::as_i64) else {
        return GetMeResult::Err(error_description(&body, status));
    };
    GetMeResult::Ok(GetMeBot {
        username: username.to_string(),
        first_name: result
            .get("first_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        id,
    })
}

/// `body.description ?? \`HTTP ${status}\`` — `??` is nullish-only, so an
/// empty string description is kept as the error text.
fn error_description(body: &Value, status: u16) -> String {
    match body.get("description") {
        Some(Value::String(desc)) => desc.clone(),
        _ => format!("HTTP {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn fake(status: u16, body: &str) -> impl GetMeFetch {
        let status = status;
        let body = body.to_string();
        struct Fake(u16, String);
        impl GetMeFetch for Fake {
            fn get(&self, _url: &str, _signal: &TimeoutSignal) -> Result<(u16, String), String> {
                Ok((self.0, self.1.clone()))
            }
        }
        Fake(status, body)
    }

    fn failing(msg: &str) -> impl GetMeFetch {
        struct Failing(String);
        impl GetMeFetch for Failing {
            fn get(&self, _url: &str, _signal: &TimeoutSignal) -> Result<(u16, String), String> {
                Err(self.0.clone())
            }
        }
        Failing(msg.to_string())
    }

    #[test]
    fn times_out_after_the_budget() {
        let sig = timeout_signal(5, None);
        assert!(!sig.is_aborted());
        std::thread::sleep(Duration::from_millis(25));
        assert!(sig.is_aborted());
        assert_eq!(sig.abort_reason(), Some(AbortReason::Timeout));
    }

    #[test]
    fn caller_abort_propagates_true() {
        let caller = AbortSignal::new();
        let sig = timeout_signal(10_000, Some(&caller));
        assert!(!sig.is_aborted());
        caller.abort();
        assert!(sig.is_aborted());
        assert_eq!(sig.abort_reason(), Some(AbortReason::Caller));
    }

    #[test]
    fn composed_signal_still_fires_on_timeout_when_caller_never_aborts() {
        let caller = AbortSignal::new();
        let sig = timeout_signal(5, Some(&caller));
        std::thread::sleep(Duration::from_millis(25));
        assert!(sig.is_aborted());
        assert_eq!(sig.abort_reason(), Some(AbortReason::Timeout));
    }

    #[test]
    fn remaining_never_underflows() {
        let sig = timeout_signal(0, None);
        assert_eq!(sig.remaining(), Duration::ZERO);
        assert!(sig.is_aborted());
        let sig = timeout_signal(10_000, None);
        assert!(sig.timeout_ms() == 10_000);
        assert!(sig.remaining() <= Duration::from_millis(10_000));
    }

    #[test]
    fn ok_true_returns_the_bots_username_and_id() {
        let f = fake(
            200,
            r#"{"ok":true,"result":{"id":7,"username":"phantom_bot","first_name":"Phantom"}}"#,
        );
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(
            r,
            GetMeResult::Ok(GetMeBot {
                username: "phantom_bot".to_string(),
                first_name: Some("Phantom".to_string()),
                id: 7,
            })
        );
    }

    #[test]
    fn ok_without_first_name_omits_it() {
        let f = fake(
            200,
            r#"{"ok":true,"result":{"id":7,"username":"phantom_bot"}}"#,
        );
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(
            r,
            GetMeResult::Ok(GetMeBot {
                username: "phantom_bot".to_string(),
                first_name: None,
                id: 7,
            })
        );
    }

    #[test]
    fn ok_false_returns_telegrams_error_description() {
        let f = fake(401, r#"{"ok":false,"description":"Unauthorized"}"#);
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(r, GetMeResult::Err("Unauthorized".to_string()));
    }

    #[test]
    fn missing_description_falls_back_to_http_status() {
        let f = fake(404, r#"{"ok":false}"#);
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(r, GetMeResult::Err("HTTP 404".to_string()));
    }

    #[test]
    fn empty_description_is_kept_like_nullish_coalescing() {
        let f = fake(401, r#"{"ok":false,"description":""}"#);
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(r, GetMeResult::Err(String::new()));
    }

    #[test]
    fn network_error_is_reported() {
        let f = failing("ECONNREFUSED");
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(r, GetMeResult::Err("network: ECONNREFUSED".to_string()));
    }

    #[test]
    fn non_json_body_is_reported() {
        let f = fake(200, "not json");
        let r = telegram_get_me("abc", &f, None);
        assert_eq!(r, GetMeResult::Err("non-JSON response (200)".to_string()));
    }

    #[test]
    fn missing_username_or_non_numeric_id_is_rejected() {
        let f = fake(200, r#"{"ok":true,"result":{"id":7}}"#);
        assert_eq!(
            telegram_get_me("abc", &f, None),
            GetMeResult::Err("HTTP 200".to_string())
        );
        let f = fake(200, r#"{"ok":true,"result":{"id":"7","username":"x"}}"#);
        assert_eq!(
            telegram_get_me("abc", &f, None),
            GetMeResult::Err("HTTP 200".to_string())
        );
        let f = fake(200, r#"{"ok":true,"result":"nope"}"#);
        assert_eq!(
            telegram_get_me("abc", &f, None),
            GetMeResult::Err("HTTP 200".to_string())
        );
    }

    #[test]
    fn pre_aborted_caller_short_circuits_without_calling_fetch() {
        struct Counting(RefCell<usize>);
        impl GetMeFetch for Counting {
            fn get(&self, _u: &str, _s: &TimeoutSignal) -> Result<(u16, String), String> {
                *self.0.borrow_mut() += 1;
                Ok((200, "{}".to_string()))
            }
        }
        let caller = AbortSignal::new();
        caller.abort();
        let f = Counting(RefCell::new(0));
        let r = telegram_get_me("abc", &f, Some(&caller));
        assert_eq!(r, GetMeResult::Err("network: aborted".to_string()));
        assert_eq!(*f.0.borrow(), 0);
    }

    #[test]
    fn request_url_is_the_bot_getme_endpoint() {
        struct Capture(RefCell<String>);
        impl GetMeFetch for Capture {
            fn get(&self, url: &str, _s: &TimeoutSignal) -> Result<(u16, String), String> {
                *self.0.borrow_mut() = url.to_string();
                Ok((
                    200,
                    r#"{"ok":true,"result":{"id":1,"username":"b"}}"#.to_string(),
                ))
            }
        }
        let f = Capture(RefCell::new(String::new()));
        let _ = telegram_get_me("abc", &f, None);
        assert_eq!(*f.0.borrow(), "https://api.telegram.org/botabc/getMe");
    }
}

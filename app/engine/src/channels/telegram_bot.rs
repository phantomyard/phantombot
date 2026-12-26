//! One Telegram bot as the native daemon talks to it
//! (`HttpTelegramTransport` in `src/channels/telegram/transport.ts`).
//!
//! Every call takes the signal of the work it belongs to. Once that is
//! aborted nothing more goes out, not even the plain-text retry of a message
//! already under way.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::commands::TELEGRAM_BOT_COMMANDS;
use super::live_reply::{ChatStatus, LiveChannel};
use super::reactions::RecentOutbound;
use crate::audio::SynthesizedAudio;
use crate::telegram_api::{telegram_get_me, GetMeFetch, GetMeResult, TimeoutSignal};
use crate::telegram_send::{HttpTelegramSender, TelegramBody, TelegramHttp, TelegramResponse};
use crate::turn::harness::AbortSignal;

pub(super) struct TelegramBot {
    token: String,
    http: Arc<dyn TelegramHttp + Send + Sync>,
    /// What each recent message said: a reaction names it by id only.
    recent: Mutex<RecentOutbound>,
}

impl TelegramBot {
    pub fn new(token: &str, http: Arc<dyn TelegramHttp + Send + Sync>) -> Self {
        Self {
            token: token.to_owned(),
            http,
            recent: Mutex::new(RecentOutbound::new()),
        }
    }

    fn call<T>(&self, signal: &AbortSignal, call: impl FnOnce(&HttpTelegramSender) -> T) -> T {
        call(&HttpTelegramSender {
            token: self.token.clone(),
            http: &Guarded {
                signal,
                http: &*self.http,
            },
        })
    }

    fn recent(&self) -> std::sync::MutexGuard<'_, RecentOutbound> {
        self.recent.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send_text(&self, signal: &AbortSignal, chat: &str, text: &str) -> Result<(), String> {
        self.call(signal, |bot| {
            bot.send_message_recorded(chat, text, |id, text| self.recent().record(chat, id, text))
        })
    }

    pub fn download(
        &self,
        signal: &AbortSignal,
        file_id: &str,
    ) -> Result<(Vec<u8>, String), String> {
        self.call(signal, |bot| bot.download_file(file_id))
    }

    /// The text of a message this bot sent, while it is remembered.
    pub fn sent_text(&self, chat: &str, message_id: &str) -> Option<String> {
        self.recent().lookup(chat, message_id).map(str::to_owned)
    }

    /// The bot's own `@username`.
    pub fn username(&self, signal: &AbortSignal) -> Result<String, String> {
        let http = Guarded {
            signal,
            http: &*self.http,
        };
        match telegram_get_me(&self.token, &http, Some(signal)) {
            GetMeResult::Ok(bot) => Ok(bot.username),
            GetMeResult::Err(error) => Err(error),
        }
    }

    pub fn register_commands(&self, signal: &AbortSignal) -> Result<(), String> {
        self.call(signal, |bot| bot.set_my_commands(TELEGRAM_BOT_COMMANDS))
    }
}

struct Guarded<'a> {
    signal: &'a AbortSignal,
    http: &'a dyn TelegramHttp,
}

impl TelegramHttp for Guarded<'_> {
    fn post(
        &self,
        url: &str,
        body: &TelegramBody,
        timeout: Duration,
    ) -> Result<TelegramResponse, String> {
        if self.signal.is_aborted() {
            // Reads as sent, so nothing retries or falls back.
            return Ok(200.into());
        }
        self.http.post(url, body, timeout)
    }

    fn get(&self, url: &str, timeout: Duration) -> Result<TelegramResponse, String> {
        if self.signal.is_aborted() {
            return Err("aborted".into());
        }
        self.http.get(url, timeout)
    }
}

impl GetMeFetch for Guarded<'_> {
    fn get(&self, url: &str, signal: &TimeoutSignal) -> Result<(u16, String), String> {
        let res = TelegramHttp::get(self, url, signal.remaining())?;
        Ok((res.status, String::from_utf8_lossy(&res.body).into_owned()))
    }
}

/// One chat of the bot, for the turn `signal` belongs to.
pub(super) struct TelegramChat {
    pub bot: Arc<TelegramBot>,
    pub id: String,
    pub signal: AbortSignal,
}

impl LiveChannel for TelegramChat {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        self.bot.send_text(&self.signal, &self.id, text)
    }

    fn send_voice(&self, audio: &SynthesizedAudio) -> Result<(), String> {
        self.bot.call(&self.signal, |bot| {
            bot.send_voice(&self.id, &audio.data, &audio.mime)
        })
    }

    fn send_status(&self, status: ChatStatus) {
        let action = match status {
            ChatStatus::Typing => "typing",
            ChatStatus::Recording => "record_voice",
            // Telegram's dots expire by themselves.
            ChatStatus::Stopped => return,
        };
        self.bot
            .call(&self.signal, |bot| bot.send_chat_action(&self.id, action));
    }
}

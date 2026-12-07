//! Telegram Bot API transport, message shaping and pacing.
//!
//! This module owns the wire contract only: it knows how to talk to
//! `api.telegram.org`, how to turn a long answer into Telegram-sized messages,
//! how to keep inside the per-chat and global rate limits, and how to keep a
//! bot token out of an error string. It knows nothing about Residents,
//! delivery queues or settings, so it is equally usable from a notification
//! sender and from a Resident bot poller.

mod api;
mod pacing;
mod redact;
mod split;
mod types;

pub use api::{
    DEFAULT_BASE_URL, HttpResponse, LONG_POLL_SECONDS, ReqwestTransport, TelegramApi,
    TelegramError, TelegramTransport, TransportFailure,
};
pub use pacing::{GLOBAL_LIMIT, GLOBAL_WINDOW_MS, PER_CHAT_INTERVAL_MS, Pacer};
pub use redact::{redact_secret, redact_token};
pub use split::{
    MAX_CAPTION_UNITS, MAX_MESSAGE_UNITS, caption_with_body, split_for_telegram, split_with_limit,
    utf16_len,
};
pub use types::{BotUser, Chat, ChatAction, Message, PhotoSize, TelegramFile, Update, User};

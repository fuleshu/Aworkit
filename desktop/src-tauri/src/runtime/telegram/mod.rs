//! Native Telegram delivery.
//!
//! Two roles share one transport and one durable delivery queue: the system bot
//! configured in Settings, and the optional bot of one Resident. This module
//! owns the queue drain, the send path, token verification and the one-way
//! notification used by alerts and by the agent tool. It never dispatches a
//! Resident pass and never writes conversation history.

mod delivery;
mod poller;

// Used by the desktop bootstrap, which lives in the binary crate.
#[allow(unused_imports)]
pub use delivery::start_delivery_worker;
pub(crate) use poller::{TelegramGateway, reconcile};

use std::sync::atomic::{AtomicU64, Ordering};

use aworkit_capability_host::telegram::{ReqwestTransport, TelegramApi, TelegramError};
use aworkit_local_store::{NewTelegramDelivery, ResidentRecord, now_epoch_ms};
use serde::{Deserialize, Serialize};

use super::service::DesktopRuntime;

/// The bot key of the one system notification bot.
pub(crate) const SYSTEM_BOT_KEY: &str = "system";

/// Which bot a delivery row belongs to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TelegramBot {
    System,
    Resident { chat_id: String },
}

impl TelegramBot {
    /// The durable key stored on a delivery row.
    pub(crate) fn key(&self) -> String {
        match self {
            Self::System => SYSTEM_BOT_KEY.to_owned(),
            Self::Resident { chat_id } => format!("resident:{chat_id}"),
        }
    }

    /// Parses a durable key. An unknown key names no bot, so its rows fail
    /// instead of being sent with the wrong token.
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        if key == SYSTEM_BOT_KEY {
            return Some(Self::System);
        }
        key.strip_prefix("resident:")
            .filter(|chat_id| !chat_id.is_empty())
            .map(|chat_id| Self::Resident {
                chat_id: chat_id.to_owned(),
            })
    }
}

/// A resolved bot: its token plus wherever it is allowed to write.
pub struct TelegramTarget {
    pub token: String,
    pub chat_id: Option<String>,
    pub username: Option<String>,
}

/// One answer to "is this bot token usable".
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramBotHealth {
    pub ok: bool,
    pub username: Option<String>,
    pub error: Option<String>,
}

/// The token to verify, named by its opaque credential reference.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TelegramVerifyInput {
    pub credential_ref: String,
}

/// A request to open one pairing window.
///
/// The credential reference travels with the request because pairing must work
/// from the verified value the surface already holds, even when the Settings
/// document has not been saved yet: a code that no poller can redeem is worse
/// than no code at all.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TelegramPairingRequest {
    pub bot_key: String,
    #[serde(default)]
    pub credential_ref: Option<String>,
    #[serde(default)]
    pub bot_username: Option<String>,
}

/// A pairing code shown in Settings, with the moment it stops working.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramPairingCode {
    pub code: String,
    pub expires_at_epoch_ms: i64,
}

/// What Settings can say about one bot without reading its token.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramBotStatus {
    pub paired: bool,
    pub chat_id: Option<String>,
    pub bot_username: Option<String>,
    pub last_error: Option<String>,
}

/// Builds the authenticated client for one token.
pub fn bot_api(token: String) -> Result<TelegramApi<ReqwestTransport>, String> {
    Ok(TelegramApi::new(ReqwestTransport::new()?, token))
}

/// Checks a stored token with `getMe`. Reads only; never saves.
pub fn verify(
    runtime: &mut DesktopRuntime,
    input: TelegramVerifyInput,
) -> Result<TelegramBotHealth, String> {
    let token = runtime.telegram_token(&input.credential_ref)?;
    let api = bot_api(token)?;
    Ok(match api.get_me() {
        Ok(bot) => TelegramBotHealth {
            ok: true,
            username: Some(bot.display_name()),
            error: None,
        },
        Err(error) => TelegramBotHealth {
            ok: false,
            username: None,
            error: Some(error.to_string()),
        },
    })
}

/// Sends one message through the configured system bot, which is the only way
/// to prove the token, the chat and the network all work at once.
pub fn send_test_message(runtime: &mut DesktopRuntime) -> Result<TelegramBotHealth, String> {
    let target = runtime.telegram_target(&TelegramBot::System)?;
    let chat_id = target
        .chat_id
        .ok_or_else(|| "no Telegram notification chat is paired yet".to_owned())?;
    let api = bot_api(target.token)?;
    match api.send_message(&chat_id, "Aworkit: Telegram notifications are connected.") {
        Ok(_) => Ok(TelegramBotHealth {
            ok: true,
            username: target.username,
            error: None,
        }),
        Err(error) => Ok(TelegramBotHealth {
            ok: false,
            username: target.username,
            error: Some(error.to_string()),
        }),
    }
}

/// Queues one outbound message. Never waits on the network: the delivery
/// worker owns every request.
pub fn enqueue(
    runtime: &mut DesktopRuntime,
    bot: &TelegramBot,
    chat_id: &str,
    text: &str,
) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    let now = now_epoch_ms();
    runtime
        .residents
        .enqueue(&NewTelegramDelivery {
            delivery_id: next_delivery_id(now),
            bot_key: bot.key(),
            chat_id: chat_id.to_owned(),
            text: text.to_owned(),
            next_attempt_at_epoch_ms: now,
            created_at_epoch_ms: now,
        })
        .map_err(|error| error.to_string())
}

/// Records the last transport failure of one bot so Settings can state it.
pub fn record_bot_error(runtime: &mut DesktopRuntime, bot: &TelegramBot, error: &str) {
    let key = bot.key();
    let offset = runtime
        .residents
        .telegram_poll_state(&key)
        .ok()
        .flatten()
        .map(|(offset, _)| offset)
        .unwrap_or(0);
    let _ = runtime
        .residents
        .set_telegram_poll_state(&key, offset, Some(error), now_epoch_ms());
}

/// Records a successful call, clearing a previous failure.
pub fn clear_bot_error(runtime: &mut DesktopRuntime, bot: &TelegramBot) {
    let key = bot.key();
    let offset = runtime
        .residents
        .telegram_poll_state(&key)
        .ok()
        .flatten()
        .map(|(offset, _)| offset)
        .unwrap_or(0);
    let _ = runtime
        .residents
        .set_telegram_poll_state(&key, offset, None, now_epoch_ms());
}

/// Where a Resident's answer belongs: the Telegram chat that produced the pass
/// when there is one, otherwise the chat the bot was paired with.
fn reply_chat(item: &aworkit_local_store::QueueItem, record: &ResidentRecord) -> Option<String> {
    item.payload
        .get("chatId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| record.telegram_chat_id.clone())
}

/// Posts one settled answer.
///
/// A Resident bot always wins over the system bot, so the same event is never
/// delivered twice to the same person. A Resident with no bot is silent here:
/// an ordinary answer is not an alert.
pub fn deliver_pass_result(
    runtime: &mut DesktopRuntime,
    record: &ResidentRecord,
    item: &aworkit_local_store::QueueItem,
    text: &str,
) -> Result<(), String> {
    if record.telegram_enabled
        && let Some(chat_id) = reply_chat(item, record)
    {
        let bot = TelegramBot::Resident {
            chat_id: record.chat_id.clone(),
        };
        return enqueue(runtime, &bot, &chat_id, text);
    }
    Ok(())
}

/// Posts a failure that stopped the Resident.
///
/// Only a pause is announced: a failure the next timer will retry is not news,
/// and announcing it would turn one flaky provider into a stream of messages.
pub fn deliver_pass_failure(
    runtime: &mut DesktopRuntime,
    record: &ResidentRecord,
    item: &aworkit_local_store::QueueItem,
    error: &str,
    paused: bool,
) -> Result<(), String> {
    if !paused {
        return Ok(());
    }
    let text = pause_message(record, &record.title, error);
    deliver_alert(runtime, record, reply_chat(item, record), &text)
}

/// Posts any other pause, named by its reason.
pub fn deliver_pause_alert(
    runtime: &mut DesktopRuntime,
    record: &ResidentRecord,
    reason: &str,
    detail: &str,
) -> Result<(), String> {
    let text = pause_message(record, reason, detail);
    deliver_alert(runtime, record, record.telegram_chat_id.clone(), &text)
}

fn deliver_alert(
    runtime: &mut DesktopRuntime,
    record: &ResidentRecord,
    preferred_chat: Option<String>,
    text: &str,
) -> Result<(), String> {
    if record.telegram_enabled
        && let Some(chat_id) = preferred_chat.or_else(|| record.telegram_chat_id.clone())
    {
        let bot = TelegramBot::Resident {
            chat_id: record.chat_id.clone(),
        };
        return enqueue(runtime, &bot, &chat_id, text);
    }
    let settings = runtime.telegram_configuration().clone();
    if settings.enabled
        && let Some(chat_id) = settings.notification_chat_id
    {
        return enqueue(runtime, &TelegramBot::System, &chat_id, text);
    }
    Ok(())
}

fn pause_message(record: &ResidentRecord, reason: &str, detail: &str) -> String {
    let detail = detail.trim();
    let detail: String = detail.chars().take(600).collect();
    format!(
        "⚠️ Resident \"{}\" stopped: {}\n\n{}\n\nReply /resume to continue, or open Aworkit.",
        record.title, reason, detail
    )
}

/// A delivery id that is unique without a database round trip.
fn next_delivery_id(now_epoch_ms: i64) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ordinal = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("telegram.{now_epoch_ms}.{ordinal}")
}

/// The backoff after a failed attempt, indexed by how many attempts have
/// already failed.
pub fn retry_delay_ms(attempts: u32) -> u64 {
    match attempts {
        0 => 1_000,
        1 => 5_000,
        2 => 30_000,
        3 => 120_000,
        _ => 600_000,
    }
}

/// Whether one settled send attempt should be retried.
pub fn should_retry(attempts: u32, error: &TelegramError) -> bool {
    error.is_retryable() && attempts < 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bot_key_round_trips() {
        assert_eq!(TelegramBot::from_key("system"), Some(TelegramBot::System));
        assert_eq!(
            TelegramBot::from_key("resident:chat.one"),
            Some(TelegramBot::Resident {
                chat_id: "chat.one".into()
            })
        );
        assert_eq!(TelegramBot::from_key("somebody-else"), None);
        assert_eq!(
            TelegramBot::Resident {
                chat_id: "chat.one".into()
            }
            .key(),
            "resident:chat.one"
        );
    }

    #[test]
    fn a_missing_chat_is_not_a_bot() {
        assert_eq!(TelegramBot::from_key("resident:"), None);
    }

    #[test]
    fn delivery_ids_do_not_repeat() {
        let first = next_delivery_id(1);
        let second = next_delivery_id(1);
        assert_ne!(first, second);
    }

    #[test]
    fn backoff_grows_and_is_bounded() {
        assert_eq!(retry_delay_ms(0), 1_000);
        assert!(retry_delay_ms(4) > retry_delay_ms(2));
    }
}

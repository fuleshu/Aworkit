//! The one thread that talks to Telegram, so no pass ever waits on a socket.
//!
//! It drains the durable delivery queue, keeps inside Telegram's per-chat and
//! global rate limits, and turns one row into as many messages as the 4096-unit
//! bound requires. Every failure either schedules a retry or settles the row as
//! failed; a token that was rejected stops the bot instead of retrying forever.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

use aworkit_capability_host::telegram::{ChatAction, Pacer, TelegramError, split_for_telegram};
use aworkit_local_store::{TelegramDeliveryRow, now_epoch_ms};

use super::{
    TelegramBot, bot_api, clear_bot_error, record_bot_error, retry_delay_ms, should_retry,
};
use crate::runtime::service::DesktopRuntime;

/// How long the worker sleeps when the queue is empty.
const IDLE: Duration = Duration::from_millis(250);
/// Rows claimed per pass, so one busy bot cannot starve the rest.
const BATCH: usize = 8;
/// Attempts per row before it is settled as failed.
const MAX_ATTEMPTS: u32 = 5;

/// Starts the delivery worker. The thread owns no runtime reference, only a
/// weak one, so it exits by itself when the runtime is dropped.
pub fn start_delivery_worker(runtime: Weak<Mutex<DesktopRuntime>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let _ = thread::Builder::new()
        .name("aworkit-telegram-delivery".into())
        .spawn(move || run(runtime, stop));
}

fn run(runtime: Weak<Mutex<DesktopRuntime>>, stop: Arc<AtomicBool>) {
    let mut pacer = Pacer::new();
    while !stop.load(Ordering::Relaxed) {
        let Some(runtime) = runtime.upgrade() else {
            return;
        };
        let due = {
            let Ok(core) = runtime.lock() else {
                return;
            };
            core.residents
                .due(now_epoch_ms(), BATCH)
                .unwrap_or_default()
        };
        if due.is_empty() {
            drop(runtime);
            thread::sleep(IDLE);
            continue;
        }
        for row in due {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            deliver(&runtime, &row, &mut pacer);
        }
        drop(runtime);
    }
}

fn deliver(runtime: &Arc<Mutex<DesktopRuntime>>, row: &TelegramDeliveryRow, pacer: &mut Pacer) {
    let Some(bot) = TelegramBot::from_key(&row.bot_key) else {
        settle_failed(runtime, row, "the delivery row names an unknown bot");
        return;
    };
    let target = {
        let Ok(mut core) = runtime.lock() else {
            return;
        };
        core.telegram_target(&bot)
    };
    let target = match target {
        Ok(target) => target,
        Err(error) => {
            settle_failed(runtime, row, &error);
            return;
        }
    };

    // Wait for this chat's slot. `reserve` returns a wait without reserving, so
    // asking again after sleeping is what actually books the send.
    for _ in 0..120 {
        let now = u64::try_from(now_epoch_ms()).unwrap_or(0);
        let wait = pacer.reserve(&row.chat_id, now);
        if wait == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(wait.min(1_000)));
    }

    let api = match bot_api(target.token) {
        Ok(api) => api,
        Err(error) => {
            settle_failed(runtime, row, &error);
            return;
        }
    };

    if matches!(bot, TelegramBot::Resident { .. }) && row.attempts == 0 {
        // Best effort: a typing indicator must never delay or fail a delivery.
        let _ = api.send_chat_action(&row.chat_id, ChatAction::Typing);
    }

    for chunk in split_for_telegram(&row.text) {
        match api.send_message(&row.chat_id, &chunk) {
            Ok(_) => {}
            Err(error) => {
                handle_failure(runtime, row, &bot, error);
                return;
            }
        }
    }

    {
        let Ok(core) = runtime.lock() else {
            return;
        };
        let _ = core
            .residents
            .mark_delivered(&row.delivery_id, now_epoch_ms());
    }
    if let Ok(mut core) = runtime.lock() {
        clear_bot_error(&mut core, &bot);
    }
}

fn handle_failure(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    row: &TelegramDeliveryRow,
    bot: &TelegramBot,
    error: TelegramError,
) {
    let attempts = row.attempts.saturating_add(1);
    let message = error.to_string();
    let Ok(mut core) = runtime.lock() else {
        return;
    };
    record_bot_error(&mut core, bot, &message);

    if error.stops_the_bot() || !should_retry(attempts, &error) {
        let _ = core.residents.mark_failed(&row.delivery_id, &message);
        return;
    }
    let now = now_epoch_ms();
    let delay = error
        .retry_after_seconds()
        .map(|seconds| seconds.saturating_mul(1_000))
        .unwrap_or_else(|| retry_delay_ms(attempts.min(MAX_ATTEMPTS)));
    let next = now.saturating_add(i64::try_from(delay).unwrap_or(60_000));
    let _ = core
        .residents
        .mark_retry(&row.delivery_id, attempts, next, &message);
}

fn settle_failed(runtime: &Arc<Mutex<DesktopRuntime>>, row: &TelegramDeliveryRow, error: &str) {
    let Ok(core) = runtime.lock() else {
        return;
    };
    let _ = core.residents.mark_failed(&row.delivery_id, error);
}

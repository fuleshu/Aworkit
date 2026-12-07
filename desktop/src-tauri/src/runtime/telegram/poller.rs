//! Resident Telegram bots: one long poller per enabled bot.
//!
//! A poller is a transport, not an executor. It reads updates, refuses anything
//! the paired user did not send, answers commands, and admits every other
//! message through the same `ResidentStore::admit` the HTTP source uses. The
//! supervisor still claims and runs the pass; nothing here dispatches one.
//!
//! Pollers are reconciled from settings by the supervisor tick, exactly like the
//! filesystem watchers and the local HTTP listener: enabling a bot starts one,
//! disabling or deleting it stops one, and no command ever starts a thread.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use aworkit_capability_host::model_images::{ImageAttachmentV1, MAX_IMAGE_SOURCE_BYTES};
use aworkit_capability_host::telegram::{LONG_POLL_SECONDS, ReqwestTransport, TelegramApi};
use aworkit_local_store::{
    AdmitError, NewQueueItem, QueueOrigin, ResidentState, ResidentTelegramSettings, now_epoch_ms,
};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{TelegramBot, bot_api, enqueue, record_bot_error};
use crate::runtime::dto::UiCommandInput;
use crate::runtime::resident::{RESIDENT_BRANCH_ID, dispatch_resident_command};
use crate::runtime::service::DesktopRuntime;

/// How long a pairing code stays usable.
const PAIRING_TTL_MS: i64 = 10 * 60 * 1_000;

/// The poller set and the open pairing sessions, in memory only.
#[derive(Clone, Default)]
pub struct TelegramGateway {
    state: Arc<Mutex<GatewayState>>,
}

#[derive(Default)]
struct GatewayState {
    pollers: BTreeMap<String, PollerHandle>,
    pairing: BTreeMap<String, PairingSession>,
}

struct PollerHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Drop for PollerHandle {
    fn drop(&mut self) {
        // Only signal. A poller may be inside a 50 s long poll, and the
        // supervisor tick that disables a bot must never wait for that socket;
        // the thread sees the flag as soon as the poll returns and exits.
        self.stop.store(true, Ordering::Relaxed);
        self.join.take();
    }
}

/// One open pairing window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PairingSession {
    pub code: String,
    pub expires_at_epoch_ms: i64,
}

impl TelegramGateway {
    /// Opens a pairing window for one bot and returns its code.
    pub(crate) fn start_pairing(&self, bot_key: &str, now_epoch_ms: i64) -> PairingSession {
        let code = six_digit_code();
        let session = PairingSession {
            code,
            expires_at_epoch_ms: now_epoch_ms + PAIRING_TTL_MS,
        };
        if let Ok(mut state) = self.state.lock() {
            state.pairing.insert(bot_key.to_owned(), session.clone());
        }
        session
    }

    /// Whether a bot currently has an unexpired pairing window.
    pub(crate) fn pairing_active(&self, bot_key: &str, now_epoch_ms: i64) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        state
            .pairing
            .retain(|_, session| session.expires_at_epoch_ms > now_epoch_ms);
        state.pairing.contains_key(bot_key)
    }

    /// The open code for a bot, if the window is still valid.
    fn pairing_code(&self, bot_key: &str, now_epoch_ms: i64) -> Option<String> {
        let Ok(state) = self.state.lock() else {
            return None;
        };
        state
            .pairing
            .get(bot_key)
            .filter(|session| session.expires_at_epoch_ms > now_epoch_ms)
            .map(|session| session.code.clone())
    }

    /// Whether any poller is running right now.
    fn idle(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.pollers.is_empty())
            .unwrap_or(true)
    }

    fn close_pairing(&self, bot_key: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.pairing.remove(bot_key);
        }
    }
}

/// Starts and stops pollers so the running set matches `wanted`.
pub(crate) fn reconcile(runtime: &Arc<Mutex<DesktopRuntime>>) {
    // One short lock answers everything the tick needs. When nothing is
    // configured the tick does no further work, so the supervisor's 250 ms
    // cadence never pays for an integration nobody enabled.
    let (gateway, wanted) = {
        let Ok(core) = runtime.lock() else {
            return;
        };
        let gateway = core.telegram_gateway.clone();
        let wanted = wanted_bots_locked(&core, &gateway);
        (gateway, wanted)
    };
    if wanted.is_empty() && gateway.idle() {
        return;
    }
    gateway.sync(runtime, wanted);
}

fn wanted_bots_locked(
    core: &DesktopRuntime,
    gateway: &TelegramGateway,
) -> BTreeMap<String, TelegramBot> {
    let now = now_epoch_ms();
    let mut wanted = BTreeMap::new();

    // The system bot is out only. It polls solely while a pairing window is
    // open, because that is the only inbound message it can ever need.
    let settings = core.telegram_configuration().clone();
    // Pairing is how a bot is set up, so an open pairing window polls even
    // before notifications are enabled; `enabled` only governs what Aworkit
    // sends, never whether a code can be redeemed.
    if settings.credential_ref.is_some() && gateway.pairing_active("system", now) {
        wanted.insert("system".to_owned(), TelegramBot::System);
    }

    for record in core.residents.list_residents().unwrap_or_default() {
        if record.telegram_enabled && record.telegram_credential_ref.is_some() {
            let chat_id = record.chat_id.clone();
            wanted.insert(
                TelegramBot::Resident {
                    chat_id: chat_id.clone(),
                }
                .key(),
                TelegramBot::Resident { chat_id },
            );
        }
    }
    wanted
}

impl TelegramGateway {
    fn sync(&self, runtime: &Arc<Mutex<DesktopRuntime>>, wanted: BTreeMap<String, TelegramBot>) {
        let mut stopped = Vec::new();
        let mut started = Vec::new();
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let running = state.pollers.keys().cloned().collect::<Vec<_>>();
            for key in running {
                if !wanted.contains_key(&key) {
                    if let Some(handle) = state.pollers.remove(&key) {
                        stopped.push(handle);
                    }
                }
            }
            for (key, bot) in wanted {
                if state.pollers.contains_key(&key) {
                    continue;
                }
                let stop = Arc::new(AtomicBool::new(false));
                let weak = Arc::downgrade(runtime);
                let gateway = self.clone();
                let thread_stop = Arc::clone(&stop);
                let join = thread::Builder::new()
                    .name(format!("aworkit-telegram-{key}"))
                    .spawn(move || run_poller(weak, bot, gateway, thread_stop))
                    .ok();
                state.pollers.insert(key, PollerHandle { stop, join });
                started.push(());
            }
        }
        drop(stopped);
        let _ = started;
    }
}

fn run_poller(
    runtime: Weak<Mutex<DesktopRuntime>>,
    bot: TelegramBot,
    gateway: TelegramGateway,
    stop: Arc<AtomicBool>,
) {
    let key = bot.key();
    let mut offset = 0i64;
    let mut backoff = 1u64;
    while !stop.load(Ordering::Relaxed) {
        let Some(runtime) = runtime.upgrade() else {
            return;
        };
        let setup = {
            let Ok(mut core) = runtime.lock() else {
                return;
            };
            let target = core.telegram_target(&bot);
            let stored = core
                .residents
                .telegram_poll_state(&key)
                .ok()
                .flatten()
                .map(|(offset, _)| offset)
                .unwrap_or(0);
            (target, stored)
        };
        let (target, stored) = setup;
        if offset == 0 {
            offset = stored;
        }
        let target = match target {
            Ok(target) => target,
            // A bot that is no longer configured is not an error worth
            // retrying: the next reconcile either fixes it or leaves it off.
            Err(_) => return,
        };
        let api = match bot_api(target.token) {
            Ok(api) => api,
            Err(_) => return,
        };
        match api.get_updates(offset, LONG_POLL_SECONDS) {
            Ok(updates) => {
                backoff = 1;
                for update in updates {
                    offset = update.update_id.saturating_add(1);
                    handle_update(
                        &runtime,
                        &bot,
                        &gateway,
                        &api,
                        update.update_id,
                        update.message,
                    );
                    if let Ok(core) = runtime.lock() {
                        let _ = core.residents.set_telegram_poll_state(
                            &key,
                            offset,
                            None,
                            now_epoch_ms(),
                        );
                    }
                }
            }
            Err(error) => {
                if let Ok(mut core) = runtime.lock() {
                    record_bot_error(&mut core, &bot, &error.to_string());
                }
                if error.stops_the_bot() {
                    return;
                }
                thread::sleep(Duration::from_secs(backoff));
                backoff = (backoff * 2).min(60);
            }
        }
        drop(runtime);
    }
}

fn handle_update(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    bot: &TelegramBot,
    gateway: &TelegramGateway,
    api: &TelegramApi<ReqwestTransport>,
    update_id: i64,
    message: Option<aworkit_capability_host::telegram::Message>,
) {
    let Some(message) = message else {
        return;
    };
    if !message.chat.is_private() {
        return;
    }
    let Some(sender) = message.from.as_ref() else {
        return;
    };
    if sender.is_bot {
        return;
    }
    let chat_id = message.chat.id.to_string();
    let user_id = sender.id.to_string();
    let text = message.prompt_text().unwrap_or_default().trim().to_owned();

    if text.starts_with('/') {
        handle_command(
            runtime,
            bot,
            gateway,
            &chat_id,
            &user_id,
            &text,
            message.message_id,
        );
        return;
    }
    let mut attachments = Vec::new();
    if let Some(photo) = message.largest_photo() {
        match download_photo(runtime, api, &photo.file_id) {
            Ok(attachment) => attachments.push(attachment),
            Err(error) => {
                // Admitting the text alone would silently drop the picture the
                // user meant the pass to see.
                reply(
                    runtime,
                    bot,
                    &chat_id,
                    &format!("I could not read that photo: {error}"),
                );
                return;
            }
        }
        // A model without image support would fail the pass with a provider
        // error much later; say it now and keep the words.
        if let TelegramBot::Resident { chat_id: resident } = bot {
            let reads_images = runtime
                .lock()
                .map(|core| core.resident_reads_images(resident).unwrap_or(true))
                .unwrap_or(true);
            if !reads_images {
                attachments.clear();
                reply(
                    runtime,
                    bot,
                    &chat_id,
                    "This Resident's model cannot read images, so the photo was not sent.",
                );
                if text.is_empty() {
                    return;
                }
            }
        }
    }
    if text.is_empty() && attachments.is_empty() {
        return;
    }
    let prompt = if text.is_empty() {
        "Here is a photo.".to_owned()
    } else {
        text
    };
    admit_prompt(
        runtime,
        bot,
        &chat_id,
        &user_id,
        &prompt,
        message.message_id,
        update_id,
        attachments,
    );
}

/// Downloads and imports one photo through the validated chat image store.
fn download_photo(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    api: &TelegramApi<ReqwestTransport>,
    file_id: &str,
) -> Result<ImageAttachmentV1, String> {
    let file = api.get_file(file_id).map_err(|error| error.to_string())?;
    let path = file
        .file_path
        .ok_or_else(|| "Telegram returned no file path".to_owned())?;
    if let Some(size) = file.file_size
        && usize::try_from(size).unwrap_or(usize::MAX) > MAX_IMAGE_SOURCE_BYTES
    {
        return Err("the photo is larger than 32 MiB".to_owned());
    }
    let bytes = api
        .download_file(&path, MAX_IMAGE_SOURCE_BYTES)
        .map_err(|error| error.to_string())?;
    let name = format!("telegram-{}.jpg", &hex_digest(file_id)[..8]);
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    core.import_telegram_photo(name, &bytes)
}

fn handle_command(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    bot: &TelegramBot,
    gateway: &TelegramGateway,
    chat_id: &str,
    user_id: &str,
    text: &str,
    message_id: i64,
) {
    let mut parts = text.split_whitespace();
    let command = parts.next().unwrap_or_default().to_ascii_lowercase();
    let argument = parts.next().unwrap_or_default().to_owned();
    let _ = message_id;

    if command == "/start" || command.starts_with("/start@") {
        let code = gateway.pairing_code(&bot.key(), now_epoch_ms());
        match (code, argument.is_empty()) {
            (Some(expected), false) if expected == argument => {
                if pair(runtime, bot, chat_id, user_id) {
                    gateway.close_pairing(&bot.key());
                    reply(runtime, bot, chat_id, "Connected. Send a message any time.");
                } else {
                    reply(
                        runtime,
                        bot,
                        chat_id,
                        "This bot is not configured for Telegram yet.",
                    );
                }
            }
            (Some(_), _) => {
                reply(
                    runtime,
                    bot,
                    chat_id,
                    "Open Aworkit, press Connect Telegram, and send /start <code> with the code it shows.",
                );
            }
            (None, _) => {
                reply(runtime, bot, chat_id, "This bot is already connected.");
            }
        }
        return;
    }

    // Every other command needs a paired sender.
    if !is_paired(runtime, bot, user_id) {
        return;
    }

    match command.as_str() {
        "/status" | "/status@*" => reply(runtime, bot, chat_id, &status_text(runtime, bot)),
        "/pause" => match resident_command(runtime, "resident_pause", bot, user_id) {
            Ok(()) => reply(runtime, bot, chat_id, "Paused."),
            Err(error) => reply(runtime, bot, chat_id, &format!("Could not pause: {error}")),
        },
        "/resume" => match resident_command(runtime, "resident_resume", bot, user_id) {
            Ok(()) => reply(runtime, bot, chat_id, "Resumed."),
            Err(error) => reply(runtime, bot, chat_id, &format!("Could not resume: {error}")),
        },
        "/help" => reply(
            runtime,
            bot,
            chat_id,
            "/status — state and queue\n/pause — stop new passes\n/resume — continue",
        ),
        _ => reply(runtime, bot, chat_id, "Unknown command. Try /help."),
    }
}

/// Binds a chat to the bot. The system bot records the notification target; a
/// Resident bot records its own chat and paired user.
fn pair(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    bot: &TelegramBot,
    chat_id: &str,
    user_id: &str,
) -> bool {
    let Ok(mut core) = runtime.lock() else {
        return false;
    };
    match bot {
        TelegramBot::System => core
            .pair_system_bot(chat_id, None, user_id)
            .map(|_| true)
            .unwrap_or(false),
        TelegramBot::Resident { chat_id: resident } => {
            let Ok(Some(record)) = core.residents.load_resident(resident, RESIDENT_BRANCH_ID)
            else {
                return false;
            };
            let settings = ResidentTelegramSettings {
                telegram_credential_ref: record.telegram_credential_ref.clone(),
                telegram_bot_username: record.telegram_bot_username.clone(),
                telegram_chat_id: Some(chat_id.to_owned()),
                telegram_paired_user_id: Some(user_id.to_owned()),
                telegram_enabled: true,
            };
            core.residents
                .update_resident_telegram(resident, RESIDENT_BRANCH_ID, &settings, now_epoch_ms())
                .is_ok()
        }
    }
}

fn is_paired(runtime: &Arc<Mutex<DesktopRuntime>>, bot: &TelegramBot, user_id: &str) -> bool {
    let Ok(core) = runtime.lock() else {
        return false;
    };
    match bot {
        TelegramBot::System => {
            core.telegram_configuration().paired_user_id.as_deref() == Some(user_id)
        }
        TelegramBot::Resident { chat_id } => {
            core.residents
                .load_resident(chat_id, RESIDENT_BRANCH_ID)
                .ok()
                .flatten()
                .and_then(|record| record.telegram_paired_user_id)
                .as_deref()
                == Some(user_id)
        }
    }
}

fn admit_prompt(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    bot: &TelegramBot,
    chat_id: &str,
    user_id: &str,
    text: &str,
    message_id: i64,
    update_id: i64,
    attachments: Vec<ImageAttachmentV1>,
) {
    let TelegramBot::Resident { chat_id: resident } = bot else {
        return;
    };
    if !is_paired(runtime, bot, user_id) {
        // Silence is deliberate: an unpaired stranger learns nothing about
        // whether this bot exists.
        return;
    }

    let Ok(mut core) = runtime.lock() else {
        return;
    };
    let record = match core.residents.load_resident(resident, RESIDENT_BRANCH_ID) {
        Ok(Some(record)) => record,
        _ => return,
    };
    match record.state {
        ResidentState::Paused => {
            let reason = record
                .pause_detail
                .clone()
                .or_else(|| record.pause_reason.map(|reason| format!("{reason:?}")))
                .unwrap_or_else(|| "paused".to_owned());
            let _ = enqueue(
                &mut core,
                bot,
                chat_id,
                &format!("This Resident is paused: {reason}\nReply /resume to continue."),
            );
            return;
        }
        ResidentState::Completed | ResidentState::Superseded => {
            let _ = enqueue(
                &mut core,
                bot,
                chat_id,
                "This Resident has finished and accepts no new messages.",
            );
            return;
        }
        ResidentState::Idle | ResidentState::Running => {}
    }

    let identity = format!("telegram:{}:{update_id}", bot.key());
    let digest = hex_digest(&identity);
    let item = NewQueueItem {
        item_id: format!("queue.{}", &digest[..32]),
        chat_id: resident.clone(),
        branch_id: RESIDENT_BRANCH_ID.to_owned(),
        source_id: None,
        origin: QueueOrigin::Telegram,
        group_key: Some(format!("telegram:{chat_id}:{message_id}")),
        prompt: text.to_owned(),
        payload: json!({
            "kind": "telegram",
            "chatId": chat_id,
            "messageId": message_id,
            "userId": user_id,
            "attachments": attachments,
        }),
        prompt_id: Some(format!("prompt.{}", &digest[..32])),
        idempotency_key: Some(identity),
        callback_url: None,
        created_at_epoch_ms: now_epoch_ms(),
    };
    let failure = match core.residents.admit(&item) {
        Ok(_) => None,
        Err(AdmitError::QueueFull { limit }) => Some(format!(
            "This Resident already has {limit} messages waiting."
        )),
        Err(error) => Some(format!("The message could not be queued: {error}")),
    };
    if let Some(failure) = failure {
        let _ = enqueue(&mut core, bot, chat_id, &failure);
    }
}

fn resident_command(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    action: &str,
    bot: &TelegramBot,
    user_id: &str,
) -> Result<(), String> {
    let TelegramBot::Resident { chat_id } = bot else {
        return Err("commands need a Resident bot".into());
    };
    let Ok(mut core) = runtime.lock() else {
        return Err("desktop runtime lock unavailable".into());
    };
    if !is_paired_locked(&core, bot, user_id) {
        return Err("this Telegram account is not paired".into());
    }
    let command_id = format!("telegram.{action}.{chat_id}.{}", now_epoch_ms());
    let input = UiCommandInput {
        schema_version: 1,
        command_id: command_id.clone(),
        expected_version: 0,
        action: action.to_owned(),
        target_id: Some(chat_id.clone()),
        payload: json!({}),
    };
    dispatch_resident_command(&mut core, input, &hex_digest(&command_id)).map(|_| ())
}

fn is_paired_locked(core: &DesktopRuntime, bot: &TelegramBot, user_id: &str) -> bool {
    let TelegramBot::Resident { chat_id } = bot else {
        return false;
    };
    core.residents
        .load_resident(chat_id, RESIDENT_BRANCH_ID)
        .ok()
        .flatten()
        .and_then(|record| record.telegram_paired_user_id)
        .as_deref()
        == Some(user_id)
}

fn status_text(runtime: &Arc<Mutex<DesktopRuntime>>, bot: &TelegramBot) -> String {
    let TelegramBot::Resident { chat_id } = bot else {
        return "Aworkit notifications are connected.".to_owned();
    };
    let Ok(core) = runtime.lock() else {
        return "The Aworkit runtime is unavailable.".to_owned();
    };
    let Ok(Some(record)) = core.residents.load_resident(chat_id, RESIDENT_BRANCH_ID) else {
        return "This Resident no longer exists.".to_owned();
    };
    let pending = core
        .residents
        .queue_snapshot(chat_id, RESIDENT_BRANCH_ID)
        .map(|snapshot| snapshot.pending_count)
        .unwrap_or(0);
    let state = match record.state {
        ResidentState::Idle => "idle",
        ResidentState::Running => "running",
        ResidentState::Paused => "paused",
        ResidentState::Completed => "completed",
        ResidentState::Superseded => "restarted",
    };
    let mut text = format!(
        "{} — {}\n{} message(s) waiting",
        record.title, state, pending
    );
    if let Some(detail) = record.pause_detail.as_deref() {
        text.push_str(&format!("\n{detail}"));
    }
    text.push_str("\n/help for commands");
    text
}

fn reply(runtime: &Arc<Mutex<DesktopRuntime>>, bot: &TelegramBot, chat_id: &str, text: &str) {
    if let Ok(mut core) = runtime.lock() {
        let _ = enqueue(&mut core, bot, chat_id, text);
    }
}

fn six_digit_code() -> String {
    let mut bytes = [0u8; 4];
    let value = if getrandom::fill(&mut bytes).is_ok() {
        u32::from_le_bytes(bytes)
    } else {
        // Never leave pairing without a code; a clock-derived fallback is still
        // single-use and expires.
        u32::try_from(now_epoch_ms() / 1000).unwrap_or(0)
    };
    format!("{:06}", value % 1_000_000)
}

fn hex_digest(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_code_is_six_digits() {
        let code = six_digit_code();
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|character| character.is_ascii_digit()));
    }

    #[test]
    fn a_pairing_session_expires() {
        let gateway = TelegramGateway::default();
        let session = gateway.start_pairing("system", 1_000);
        assert!(gateway.pairing_active("system", 1_000));
        assert_eq!(
            gateway.pairing_code("system", 1_000),
            Some(session.code.clone())
        );
        assert!(!gateway.pairing_active("system", session.expires_at_epoch_ms + 1));
    }

    #[test]
    fn the_update_identity_is_stable_and_unique() {
        let first = hex_digest("telegram:resident:chat.one:7");
        let second = hex_digest("telegram:resident:chat.one:7");
        let third = hex_digest("telegram:resident:chat.one:8");
        assert_eq!(first, second);
        assert_ne!(first, third);
    }
}

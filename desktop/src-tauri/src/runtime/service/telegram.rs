//! Telegram configuration as the runtime sees it.
//!
//! The bot token lives in the credential vault, so only a `service` child may
//! read it: the vault field is private to this module tree, and the gateway and
//! delivery worker ask these methods instead of holding a token.

use std::collections::BTreeSet;

use aworkit_local_store::{ResidentRecord, now_epoch_ms};

use super::DesktopRuntime;
use crate::runtime::resident::RESIDENT_BRANCH_ID;
use crate::runtime::settings_v2::TelegramConfigurationV2;
use crate::runtime::telegram::{
    TelegramBot, TelegramBotStatus, TelegramPairingCode, TelegramPairingRequest, TelegramTarget,
};

impl DesktopRuntime {
    /// The stored system-bot configuration.
    pub(crate) fn telegram_configuration(&self) -> &TelegramConfigurationV2 {
        &self.documents.settings().telegram
    }

    /// Resolves the token and destination of one bot.
    ///
    /// A disabled bot, a missing token or a missing chat is an error the caller
    /// reports, never a silent no-op.
    pub(crate) fn telegram_target(&mut self, bot: &TelegramBot) -> Result<TelegramTarget, String> {
        match bot {
            TelegramBot::System => {
                let settings = self.documents.settings().telegram.clone();
                if !settings.enabled {
                    return Err("Telegram notifications are disabled in Settings".into());
                }
                let reference = settings
                    .credential_ref
                    .ok_or_else(|| "no Telegram bot token is stored in Settings".to_owned())?;
                let token = self.telegram_token(&reference)?;
                Ok(TelegramTarget {
                    token,
                    chat_id: settings.notification_chat_id,
                    username: settings.bot_username,
                })
            }
            TelegramBot::Resident { chat_id } => {
                let record = self.resident_record(chat_id)?;
                if !record.telegram_enabled {
                    return Err(format!(
                        "Telegram is disabled for Resident '{}'",
                        record.title
                    ));
                }
                let reference = record.telegram_credential_ref.clone().ok_or_else(|| {
                    format!("Resident '{}' has no Telegram bot token", record.title)
                })?;
                let token = self.telegram_token(&reference)?;
                Ok(TelegramTarget {
                    token,
                    chat_id: record.telegram_chat_id.clone(),
                    username: record.telegram_bot_username.clone(),
                })
            }
        }
    }

    /// Reads the one `token` field of a stored bot credential.
    pub(crate) fn telegram_token(&mut self, reference: &str) -> Result<String, String> {
        let known = self
            .documents
            .settings()
            .credential(reference)
            .is_some_and(|credential| credential.field_names.iter().any(|field| field == "token"));
        if !known {
            return Err(format!(
                "credential '{reference}' is not a Telegram bot token"
            ));
        }
        let mut fields = self
            .credentials
            .resolve_fields(reference, BTreeSet::from(["token".to_owned()]))?;
        let token = fields
            .remove("token")
            .ok_or_else(|| "the Telegram credential has no token".to_owned())?;
        String::from_utf8(token.to_vec())
            .map_err(|_| "the Telegram bot token is not valid UTF-8".to_owned())
    }

    /// Replaces the system-bot section under the Settings version lock.
    pub(crate) fn save_telegram_configuration(
        &mut self,
        telegram: TelegramConfigurationV2,
    ) -> Result<u64, String> {
        let mut settings = self.documents.settings().clone();
        settings.telegram = telegram;
        let version = self.documents.settings_version();
        self.documents.save_settings(version, settings)
    }

    /// Updates the pairing of the system bot without touching anything else.
    pub(crate) fn pair_system_bot(
        &mut self,
        chat_id: &str,
        chat_label: Option<&str>,
        user_id: &str,
    ) -> Result<u64, String> {
        let mut telegram = self.documents.settings().telegram.clone();
        telegram.notification_chat_id = Some(chat_id.to_owned());
        telegram.notification_chat_label = chat_label.map(str::to_owned);
        telegram.paired_user_id = Some(user_id.to_owned());
        self.save_telegram_configuration(telegram)
    }

    /// Opens a pairing window for one bot. A window is the only moment the
    /// system bot polls Telegram at all.
    pub fn telegram_start_pairing(
        &mut self,
        request: TelegramPairingRequest,
    ) -> Result<TelegramPairingCode, String> {
        match request.bot_key.as_str() {
            "system" => {
                // The verified reference travels with the request, so a token
                // that exists only in the Settings draft still opens a pairing
                // window: the section is persisted here instead of depending
                // on the surrounding editor's save.
                let mut telegram = self.telegram_configuration().clone();
                let mut dirty = false;
                if let Some(reference) = request.credential_ref.as_deref() {
                    self.telegram_token(reference)?;
                    if telegram.credential_ref.as_deref() != Some(reference) {
                        // A different bot is a different conversation: the old
                        // chat belongs to the previous bot.
                        telegram.credential_ref = Some(reference.to_owned());
                        telegram.notification_chat_id = None;
                        telegram.notification_chat_label = None;
                        telegram.paired_user_id = None;
                        dirty = true;
                    }
                }
                if let Some(username) = request.bot_username.clone()
                    && telegram.bot_username.as_deref() != Some(username.as_str())
                {
                    telegram.bot_username = Some(username);
                    dirty = true;
                }
                if dirty {
                    self.save_telegram_configuration(telegram)?;
                }
                if self.telegram_configuration().credential_ref.is_none() {
                    return Err("store and verify the Telegram bot token first".into());
                }
            }
            key if key.starts_with("resident:") => {
                let record = self.resident_record(&key["resident:".len()..])?;
                if !record.telegram_enabled || record.telegram_credential_ref.is_none() {
                    return Err(
                        "enable the Resident's Telegram bot and verify its token first".into(),
                    );
                }
            }
            _ => return Err("unknown Telegram bot".into()),
        }
        let session = self
            .telegram_gateway
            .start_pairing(&request.bot_key, now_epoch_ms());
        Ok(TelegramPairingCode {
            code: session.code,
            expires_at_epoch_ms: session.expires_at_epoch_ms,
        })
    }

    /// What Settings can say about one bot without reading its token.
    pub fn telegram_bot_status(&self, bot_key: &str) -> Result<TelegramBotStatus, String> {
        let last_error = self
            .residents
            .telegram_poll_state(bot_key)
            .ok()
            .flatten()
            .and_then(|(_, error)| error);
        match bot_key {
            "system" => {
                let settings = self.telegram_configuration();
                Ok(TelegramBotStatus {
                    paired: settings.notification_chat_id.is_some(),
                    chat_id: settings.notification_chat_id.clone(),
                    bot_username: settings.bot_username.clone(),
                    last_error,
                })
            }
            key if key.starts_with("resident:") => {
                let record = self.resident_record(&key["resident:".len()..])?;
                Ok(TelegramBotStatus {
                    paired: record.telegram_chat_id.is_some()
                        && record.telegram_paired_user_id.is_some(),
                    chat_id: record.telegram_chat_id,
                    bot_username: record.telegram_bot_username,
                    last_error,
                })
            }
            _ => Err("unknown Telegram bot".into()),
        }
    }

    /// Whether the Resident's workflow can actually read an image.
    ///
    /// Every model-bearing node is checked, because a workflow may route an
    /// image through more than one tier. An unresolved tier is left to the pass
    /// that will fail with its own, more specific message.
    pub(crate) fn resident_reads_images(&self, chat_id: &str) -> Result<bool, String> {
        let record = self.resident_record(chat_id)?;
        let snapshot = self.documents.workflow_snapshot_for(&record.workflow_id);
        for tier in super::graph_model_tier_ids(&snapshot.document) {
            match super::resolve_workflow_model(self.documents.settings(), &tier) {
                Ok(resolved) => {
                    if !resolved
                        .model
                        .capabilities
                        .iter()
                        .any(|capability| capability == "vision")
                    {
                        return Ok(false);
                    }
                }
                Err(_) => return Ok(true),
            }
        }
        Ok(true)
    }

    /// Imports a Telegram photo through the same validated, content-addressed
    /// image store a pasted picture uses.
    pub(crate) fn import_telegram_photo(
        &self,
        name: String,
        bytes: &[u8],
    ) -> Result<aworkit_capability_host::model_images::ImageAttachmentV1, String> {
        self.images.import_bytes(name, bytes)
    }

    fn resident_record(&self, chat_id: &str) -> Result<ResidentRecord, String> {
        self.residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| format!("cannot read Resident '{}': {error}", chat_id))?
            .ok_or_else(|| format!("Resident '{}' does not exist", chat_id))
    }
}

//! Resident record lifecycle, settings, pass bookkeeping, and stream mode.
//!
//! These operations change one Resident row (and, for completion, the queue and
//! source rows the terminal state governs) in a single transaction. They never
//! touch canonical semantic events and never inspect or hold a caller's work.

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::{
    ResidentStore,
    model::{
        CreateResidentRequest, MAX_TELEGRAM_ATTEMPTS, NewTelegramDelivery, PauseReason,
        ResidentRecord, ResidentState, ResidentTelegramSettings, RestartOutcome,
        RestartResidentRequest, TelegramDeliveryRow, TelegramDeliveryState, invalid_value,
        normalize_resident_prompt, validate_epoch_ms, validate_identifier, validate_local_day,
        validate_pass_outcome, validate_pause_detail, validate_telegram_bot_key,
        validate_telegram_chat_id, validate_telegram_error, validate_telegram_settings,
        validate_telegram_text, validate_title,
    },
};
use crate::StoreError;

/// Canonical column order for every Resident read in this module.
pub(super) const RESIDENT_COLUMNS: &str = "chat_id, branch_id, title, workflow_id, project_id, \
     state, pause_reason, pause_detail, provider_failure_streak, daily_budget_micros, \
     provider_retry_limit, created_at_epoch_ms, updated_at_epoch_ms, \
     last_pass_started_at_epoch_ms, last_pass_finished_at_epoch_ms, last_pass_outcome, \
     usage_cursor_sequence, budget_warning_day, unpriced_usage, prompt, \
     telegram_credential_ref, telegram_bot_username, telegram_chat_id, \
     telegram_paired_user_id, telegram_enabled";

/// Raw row shape; enum strings are converted outside the SQLite closure.
pub(super) struct ResidentRow {
    pub(super) chat_id: String,
    pub(super) branch_id: String,
    pub(super) title: String,
    pub(super) workflow_id: String,
    pub(super) project_id: Option<String>,
    pub(super) state: String,
    pub(super) pause_reason: Option<String>,
    pub(super) pause_detail: Option<String>,
    pub(super) provider_failure_streak: i64,
    pub(super) daily_budget_micros: Option<i64>,
    pub(super) provider_retry_limit: i64,
    pub(super) created_at_epoch_ms: i64,
    pub(super) updated_at_epoch_ms: i64,
    pub(super) last_pass_started_at_epoch_ms: Option<i64>,
    pub(super) last_pass_finished_at_epoch_ms: Option<i64>,
    pub(super) last_pass_outcome: Option<String>,
    pub(super) usage_cursor_sequence: i64,
    pub(super) budget_warning_day: Option<String>,
    pub(super) unpriced_usage: i64,
    pub(super) prompt: Option<String>,
    pub(super) telegram_credential_ref: Option<String>,
    pub(super) telegram_bot_username: Option<String>,
    pub(super) telegram_chat_id: Option<String>,
    pub(super) telegram_paired_user_id: Option<String>,
    pub(super) telegram_enabled: i64,
}

impl ResidentRow {
    pub(super) fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            chat_id: row.get(0)?,
            branch_id: row.get(1)?,
            title: row.get(2)?,
            workflow_id: row.get(3)?,
            project_id: row.get(4)?,
            state: row.get(5)?,
            pause_reason: row.get(6)?,
            pause_detail: row.get(7)?,
            provider_failure_streak: row.get(8)?,
            daily_budget_micros: row.get(9)?,
            provider_retry_limit: row.get(10)?,
            created_at_epoch_ms: row.get(11)?,
            updated_at_epoch_ms: row.get(12)?,
            last_pass_started_at_epoch_ms: row.get(13)?,
            last_pass_finished_at_epoch_ms: row.get(14)?,
            last_pass_outcome: row.get(15)?,
            usage_cursor_sequence: row.get(16)?,
            budget_warning_day: row.get(17)?,
            unpriced_usage: row.get(18)?,
            prompt: row.get(19)?,
            telegram_credential_ref: row.get(20)?,
            telegram_bot_username: row.get(21)?,
            telegram_chat_id: row.get(22)?,
            telegram_paired_user_id: row.get(23)?,
            telegram_enabled: row.get(24)?,
        })
    }

    pub(super) fn into_record(self) -> Result<ResidentRecord, StoreError> {
        Ok(ResidentRecord {
            chat_id: self.chat_id,
            branch_id: self.branch_id,
            title: self.title,
            workflow_id: self.workflow_id,
            project_id: self.project_id,
            state: ResidentState::parse(&self.state)?,
            pause_reason: self
                .pause_reason
                .as_deref()
                .map(PauseReason::parse)
                .transpose()?,
            pause_detail: self.pause_detail,
            provider_failure_streak: u32::try_from(self.provider_failure_streak)
                .map_err(|_| StoreError::InvalidStoredData)?,
            daily_budget_micros: self.daily_budget_micros,
            provider_retry_limit: u32::try_from(self.provider_retry_limit)
                .map_err(|_| StoreError::InvalidStoredData)?,
            created_at_epoch_ms: self.created_at_epoch_ms,
            updated_at_epoch_ms: self.updated_at_epoch_ms,
            last_pass_started_at_epoch_ms: self.last_pass_started_at_epoch_ms,
            last_pass_finished_at_epoch_ms: self.last_pass_finished_at_epoch_ms,
            last_pass_outcome: self.last_pass_outcome,
            usage_cursor_sequence: u64::try_from(self.usage_cursor_sequence)
                .map_err(|_| StoreError::InvalidStoredData)?,
            budget_warning_day: self.budget_warning_day,
            unpriced_usage: self.unpriced_usage != 0,
            prompt: self.prompt,
            telegram_credential_ref: self.telegram_credential_ref,
            telegram_bot_username: self.telegram_bot_username,
            telegram_chat_id: self.telegram_chat_id,
            telegram_paired_user_id: self.telegram_paired_user_id,
            telegram_enabled: self.telegram_enabled != 0,
        })
    }
}

impl ResidentStore {
    /// Creates one Resident row and marks its Chat stream as `mode = 'resident'`.
    ///
    /// The stream row is inserted with head 0 when it does not exist yet, so a
    /// Resident can be created before its first pass commits any event. An
    /// existing stream keeps its events and only gains the Resident mode.
    pub fn create_resident(
        &self,
        request: &CreateResidentRequest,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", &request.chat_id)?;
        validate_identifier("branch_id", &request.branch_id)?;
        validate_title(&request.title)?;
        validate_identifier("workflow_id", &request.workflow_id)?;
        if let Some(project_id) = &request.project_id {
            validate_identifier("project_id", project_id)?;
        }
        validate_epoch_ms("created_at_epoch_ms", request.created_at_epoch_ms)?;
        validate_budget(request.daily_budget_micros)?;
        validate_retry_limit(request.provider_retry_limit)?;
        let prompt = normalize_resident_prompt(request.prompt.as_deref())?;

        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(
                     SELECT 1 FROM residents WHERE chat_id = ?1 AND branch_id = ?2
                 )",
            params![request.chat_id, request.branch_id],
            |row| row.get(0),
        )?;
        if exists {
            return Err(StoreError::ResidentAlreadyExists {
                chat_id: request.chat_id.clone(),
                branch_id: request.branch_id.clone(),
            });
        }
        transaction.execute(
            "INSERT INTO chat_streams(chat_id, branch_id, run_id, head_sequence, aggregate_version, mode)
             VALUES (?1, ?2, ?1, 0, 0, 'resident')
             ON CONFLICT(chat_id, branch_id) DO UPDATE SET mode = 'resident'",
            params![request.chat_id, request.branch_id],
        )?;
        transaction.execute(
            "INSERT INTO residents(
                 chat_id, branch_id, title, workflow_id, project_id, state,
                 pause_reason, pause_detail, provider_failure_streak,
                 daily_budget_micros, provider_retry_limit, prompt,
                 telegram_credential_ref, telegram_bot_username, telegram_chat_id,
                 telegram_paired_user_id, telegram_enabled,
                 created_at_epoch_ms, updated_at_epoch_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle', NULL, NULL, 0, ?6, ?7, ?8,
                       NULL, NULL, NULL, NULL, 0, ?9, ?9)",
            params![
                request.chat_id,
                request.branch_id,
                request.title,
                request.workflow_id,
                request.project_id,
                request.daily_budget_micros,
                request.provider_retry_limit,
                prompt,
                request.created_at_epoch_ms,
            ],
        )?;
        let record = load_in_transaction(&transaction, &request.chat_id, &request.branch_id)?
            .ok_or(StoreError::ResidentNotFound {
                chat_id: request.chat_id.clone(),
                branch_id: request.branch_id.clone(),
            })?;
        transaction.commit()?;
        Ok(record)
    }

    /// Restarts one Resident into a fresh Chat/Run in a single transaction.
    ///
    /// The new row copies the Resident's configuration, standing prompt, every
    /// source (with the caller's new source identity) and today's usage; it
    /// resets the conversation, queue, failure streak and pass timestamps.
    /// Sources are copied with no cursor, so the supervisor arms them on its
    /// next tick instead of firing a catch-up burst. The old Run becomes
    /// `superseded`, its sources are disabled and its pending prompts dropped.
    ///
    /// A missing, extra or duplicated source mapping is refused before any
    /// write, so a malformed restart never leaves half a Run behind.
    pub fn restart_resident(
        &self,
        request: &RestartResidentRequest,
    ) -> Result<RestartOutcome, StoreError> {
        validate_identifier("chat_id", &request.old_chat_id)?;
        validate_identifier("branch_id", &request.old_branch_id)?;
        validate_identifier("chat_id", &request.new_chat_id)?;
        validate_identifier("branch_id", &request.new_branch_id)?;
        validate_epoch_ms("created_at_epoch_ms", request.at_epoch_ms)?;
        validate_local_day(&request.local_day)?;

        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old = load_in_transaction(&transaction, &request.old_chat_id, &request.old_branch_id)?
            .ok_or_else(|| StoreError::ResidentNotFound {
                chat_id: request.old_chat_id.clone(),
                branch_id: request.old_branch_id.clone(),
            })?;
        if old.state == ResidentState::Superseded {
            return Err(StoreError::ResidentAlreadySuperseded {
                chat_id: old.chat_id,
            });
        }
        let sources = super::sources::sources_in_transaction(
            &transaction,
            &request.old_chat_id,
            &request.old_branch_id,
        )?;
        validate_source_mapping(&sources, &request.source_ids)?;

        let resident_exists: bool = transaction.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM residents WHERE chat_id = ?1 AND branch_id = ?2
             )",
            params![request.new_chat_id, request.new_branch_id],
            |row| row.get(0),
        )?;
        let stream_exists: bool = transaction.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM chat_streams WHERE chat_id = ?1 AND branch_id = ?2
             )",
            params![request.new_chat_id, request.new_branch_id],
            |row| row.get(0),
        )?;
        if resident_exists || stream_exists {
            return Err(StoreError::ResidentAlreadyExists {
                chat_id: request.new_chat_id.clone(),
                branch_id: request.new_branch_id.clone(),
            });
        }

        transaction.execute(
            "INSERT INTO chat_streams(chat_id, branch_id, run_id, head_sequence, aggregate_version, mode)
             VALUES (?1, ?2, ?1, 0, 0, 'resident')",
            params![request.new_chat_id, request.new_branch_id],
        )?;
        transaction.execute(
            "INSERT INTO residents(
                 chat_id, branch_id, title, workflow_id, project_id, state,
                 pause_reason, pause_detail, provider_failure_streak,
                 daily_budget_micros, provider_retry_limit, prompt,
                 created_at_epoch_ms, updated_at_epoch_ms,
                 last_pass_started_at_epoch_ms, last_pass_finished_at_epoch_ms,
                 last_pass_outcome, usage_cursor_sequence, budget_warning_day, unpriced_usage,
                 telegram_credential_ref, telegram_bot_username, telegram_chat_id,
                 telegram_paired_user_id, telegram_enabled
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle', NULL, NULL, 0, ?6, ?7, ?8, ?9, ?9,
                       NULL, NULL, NULL, 0, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                request.new_chat_id,
                request.new_branch_id,
                old.title,
                old.workflow_id,
                old.project_id,
                old.daily_budget_micros,
                old.provider_retry_limit,
                old.prompt,
                request.at_epoch_ms,
                old.budget_warning_day,
                i64::from(old.unpriced_usage),
                // A restart keeps the bot binding: the new Run is still the
                // same Resident, so its DM continues where the old one left off.
                old.telegram_credential_ref,
                old.telegram_bot_username,
                old.telegram_chat_id,
                old.telegram_paired_user_id,
                i64::from(old.telegram_enabled),
            ],
        )?;
        for source in &sources {
            let new_source_id = request
                .source_ids
                .iter()
                .find(|mapping| mapping.old_source_id == source.source_id)
                .map(|mapping| mapping.new_source_id.as_str())
                .ok_or_else(|| StoreError::ResidentSourceMappingInvalid {
                    reason: format!("source '{}' has no new identity", source.source_id),
                })?;
            transaction.execute(
                "INSERT INTO resident_sources(
                     source_id, chat_id, branch_id, kind, enabled, config, prompt,
                     next_due_at_epoch_ms, last_fired_at_epoch_ms, created_at_epoch_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8)",
                params![
                    new_source_id,
                    request.new_chat_id,
                    request.new_branch_id,
                    source.kind.as_str(),
                    i64::from(source.enabled),
                    serde_json::to_string(&source.config)?,
                    source.prompt,
                    request.at_epoch_ms,
                ],
            )?;
        }
        // Today's spend follows the Resident: restarting is not a new budget.
        let usage: Option<(i64, i64, i64)> = transaction
            .query_row(
                "SELECT model_micros, tool_micros, passes FROM resident_usage
                 WHERE chat_id = ?1 AND branch_id = ?2 AND local_day = ?3",
                params![
                    request.old_chat_id,
                    request.old_branch_id,
                    request.local_day
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((model_micros, tool_micros, passes)) = usage {
            transaction.execute(
                "INSERT INTO resident_usage(
                     chat_id, branch_id, local_day, model_micros, tool_micros, passes
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    request.new_chat_id,
                    request.new_branch_id,
                    request.local_day,
                    model_micros,
                    tool_micros,
                    passes,
                ],
            )?;
        }

        transaction.execute(
            "UPDATE residents
             SET state = 'superseded', pause_reason = NULL, pause_detail = NULL,
                 updated_at_epoch_ms = ?3
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![
                request.old_chat_id,
                request.old_branch_id,
                request.at_epoch_ms
            ],
        )?;
        let dropped = transaction.execute(
            "UPDATE resident_queue
             SET status = 'dropped', finished_at_epoch_ms = ?3
             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'",
            params![
                request.old_chat_id,
                request.old_branch_id,
                request.at_epoch_ms
            ],
        )?;
        transaction.execute(
            "UPDATE resident_sources SET enabled = 0
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![request.old_chat_id, request.old_branch_id],
        )?;

        let resident =
            load_in_transaction(&transaction, &request.new_chat_id, &request.new_branch_id)?
                .ok_or_else(|| StoreError::ResidentNotFound {
                    chat_id: request.new_chat_id.clone(),
                    branch_id: request.new_branch_id.clone(),
                })?;
        let sources = super::sources::sources_in_transaction(
            &transaction,
            &request.new_chat_id,
            &request.new_branch_id,
        )?;
        transaction.commit()?;
        Ok(RestartOutcome {
            resident,
            sources,
            dropped_items: u64::try_from(dropped).map_err(|_| StoreError::InvalidStoredData)?,
        })
    }

    /// Loads one Resident, or `None` when the pair is not a Resident.
    pub fn load_resident(
        &self,
        chat_id: &str,
        branch_id: &str,
    ) -> Result<Option<ResidentRecord>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let row = connection
            .query_row(
                &format!(
                    "SELECT {RESIDENT_COLUMNS} FROM residents WHERE chat_id = ?1 AND branch_id = ?2"
                ),
                params![chat_id, branch_id],
                ResidentRow::read,
            )
            .optional()?;
        row.map(ResidentRow::into_record).transpose()
    }

    /// Lists every Resident in insertion order.
    pub fn list_residents(&self) -> Result<Vec<ResidentRecord>, StoreError> {
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {RESIDENT_COLUMNS} FROM residents
             ORDER BY created_at_epoch_ms, rowid"
        ))?;
        let rows = statement
            .query_map([], ResidentRow::read)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(ResidentRow::into_record).collect()
    }

    /// Moves a Resident to a lifecycle state.
    ///
    /// `paused` requires a reason and every other state clears it. Entering
    /// `completed` is terminal: pending prompts become `dropped` and sources are
    /// disabled in the same transaction, as the lifecycle contract requires.
    pub fn set_resident_state(
        &self,
        chat_id: &str,
        branch_id: &str,
        state: ResidentState,
        pause_reason: Option<PauseReason>,
        pause_detail: Option<&str>,
        at_epoch_ms: i64,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        validate_pause_detail(pause_detail)?;
        match (state, pause_reason) {
            (ResidentState::Paused, Some(_)) => {}
            (ResidentState::Paused, None) => {
                return Err(invalid_value(
                    "pause_reason",
                    "is required when the Resident is paused",
                ));
            }
            (
                ResidentState::Idle
                | ResidentState::Running
                | ResidentState::Completed
                | ResidentState::Superseded,
                Some(_),
            ) => {
                return Err(invalid_value(
                    "pause_reason",
                    "is only valid when the Resident is paused",
                ));
            }
            (
                ResidentState::Idle
                | ResidentState::Running
                | ResidentState::Completed
                | ResidentState::Superseded,
                None,
            ) => {}
        }

        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A superseded Run is terminal: a pass that was already in flight when
        // the Restart landed settles its queue row, but it can never move the
        // durable state again. The guard is inside the write so a racing
        // settlement cannot slip between a read and an update.
        let changed = transaction.execute(
            "UPDATE residents
             SET state = ?3, pause_reason = ?4, pause_detail = ?5, updated_at_epoch_ms = ?6
             WHERE chat_id = ?1 AND branch_id = ?2
               AND (state <> 'superseded' OR ?3 = 'superseded')",
            params![
                chat_id,
                branch_id,
                state.as_str(),
                pause_reason.map(PauseReason::as_str),
                pause_detail,
                at_epoch_ms,
            ],
        )?;
        if changed == 0 {
            let current = load_in_transaction(&transaction, chat_id, branch_id)?;
            return match current {
                Some(current) if current.state == ResidentState::Superseded => {
                    transaction.commit()?;
                    Ok(current)
                }
                Some(_) => Err(StoreError::InvalidStoredData),
                None => Err(StoreError::ResidentNotFound {
                    chat_id: chat_id.to_owned(),
                    branch_id: branch_id.to_owned(),
                }),
            };
        }
        if matches!(state, ResidentState::Completed | ResidentState::Superseded) {
            transaction.execute(
                "UPDATE resident_queue
                 SET status = 'dropped', finished_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'",
                params![chat_id, branch_id, at_epoch_ms],
            )?;
            transaction.execute(
                "UPDATE resident_sources SET enabled = 0
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id],
            )?;
        }
        let record = load_in_transaction(&transaction, chat_id, branch_id)?.ok_or_else(|| {
            StoreError::ResidentNotFound {
                chat_id: chat_id.to_owned(),
                branch_id: branch_id.to_owned(),
            }
        })?;
        transaction.commit()?;
        Ok(record)
    }

    /// Renames a Resident without changing its lifecycle.
    pub fn set_resident_title(
        &self,
        chat_id: &str,
        branch_id: &str,
        title: &str,
        at_epoch_ms: i64,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_title(title)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = load_in_transaction(&transaction, chat_id, branch_id)?.ok_or_else(|| {
            StoreError::ResidentNotFound {
                chat_id: chat_id.to_owned(),
                branch_id: branch_id.to_owned(),
            }
        })?;
        if current.state == ResidentState::Superseded {
            return Err(StoreError::ResidentAlreadySuperseded {
                chat_id: current.chat_id,
            });
        }
        let changed = transaction.execute(
            "UPDATE residents SET title = ?3, updated_at_epoch_ms = ?4
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![chat_id, branch_id, title, at_epoch_ms],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let record = load_in_transaction(&transaction, chat_id, branch_id)?;
        transaction.commit()?;
        record.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })
    }

    /// Replaces the Resident settings in one transaction.
    ///
    /// Callers pass the resolved values, not "omitted" markers: a settings
    /// command keeps the stored value itself when the payload omitted a field.
    pub fn update_resident_settings(
        &self,
        chat_id: &str,
        branch_id: &str,
        daily_budget_micros: Option<i64>,
        provider_retry_limit: u32,
        prompt: Option<&str>,
        at_epoch_ms: i64,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_budget(daily_budget_micros)?;
        validate_retry_limit(provider_retry_limit)?;
        let prompt = normalize_resident_prompt(prompt)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = load_in_transaction(&transaction, chat_id, branch_id)?.ok_or_else(|| {
            StoreError::ResidentNotFound {
                chat_id: chat_id.to_owned(),
                branch_id: branch_id.to_owned(),
            }
        })?;
        if current.state == ResidentState::Superseded {
            return Err(StoreError::ResidentAlreadySuperseded {
                chat_id: current.chat_id,
            });
        }
        let changed = transaction.execute(
            "UPDATE residents
             SET daily_budget_micros = ?3, provider_retry_limit = ?4, prompt = ?5,
                 updated_at_epoch_ms = ?6
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![
                chat_id,
                branch_id,
                daily_budget_micros,
                provider_retry_limit,
                prompt,
                at_epoch_ms
            ],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let record = load_in_transaction(&transaction, chat_id, branch_id)?;
        transaction.commit()?;
        record.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })
    }

    /// Records that a pass began and puts the Resident in `running`.
    pub fn record_pass_started(
        &self,
        chat_id: &str,
        branch_id: &str,
        at_epoch_ms: i64,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("last_pass_started_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE residents
             SET state = 'running', pause_reason = NULL, pause_detail = NULL,
                 last_pass_started_at_epoch_ms = ?3, updated_at_epoch_ms = ?3
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![chat_id, branch_id, at_epoch_ms],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let record = load_in_transaction(&transaction, chat_id, branch_id)?;
        transaction.commit()?;
        record.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })
    }

    /// Records the pass outcome and returns a still-running Resident to `idle`.
    ///
    /// A paused or completed row keeps its terminal state; the supervisor sets
    /// a pause explicitly after this record when a failure requires one.
    pub fn record_pass_finished(
        &self,
        chat_id: &str,
        branch_id: &str,
        at_epoch_ms: i64,
        outcome: Option<&str>,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("last_pass_finished_at_epoch_ms", at_epoch_ms)?;
        validate_pass_outcome(outcome)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE residents
             SET last_pass_finished_at_epoch_ms = ?3,
                 last_pass_outcome = ?4,
                 updated_at_epoch_ms = ?3,
                 state = CASE WHEN state = 'running' THEN 'idle' ELSE state END,
                 pause_reason = CASE WHEN state = 'running' THEN NULL ELSE pause_reason END,
                 pause_detail = CASE WHEN state = 'running' THEN NULL ELSE pause_detail END
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![chat_id, branch_id, at_epoch_ms, outcome],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let record = load_in_transaction(&transaction, chat_id, branch_id)?;
        transaction.commit()?;
        record.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })
    }

    /// Increments or clears the consecutive provider-failure streak.
    ///
    /// Returns the new streak. This is telemetry for the supervisor boundary; it
    /// never cancels a pass and never mutates the queue.
    pub fn bump_provider_failure_streak(
        &self,
        chat_id: &str,
        branch_id: &str,
        reset: bool,
        at_epoch_ms: i64,
    ) -> Result<u32, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let streak = if reset {
            let changed = transaction.execute(
                "UPDATE residents
                 SET provider_failure_streak = 0, updated_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id, at_epoch_ms],
            )?;
            ensure_updated(changed, chat_id, branch_id)?;
            0
        } else {
            let changed = transaction.execute(
                "UPDATE residents
                 SET provider_failure_streak = provider_failure_streak + 1,
                     updated_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id, at_epoch_ms],
            )?;
            ensure_updated(changed, chat_id, branch_id)?;
            transaction.query_row(
                "SELECT provider_failure_streak FROM residents
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id],
                |row| row.get::<_, i64>(0),
            )?
        };
        transaction.commit()?;
        u32::try_from(streak).map_err(|_| StoreError::InvalidStoredData)
    }

    /// Replaces the per-Run Telegram binding in one transaction.
    ///
    /// The caller passes the resolved binding, exactly like
    /// [`Self::update_resident_settings`]: an omitted field keeps the stored
    /// value at the command layer, never here. A superseded Run is refused,
    /// because a Restart already handed the binding to the new Run.
    pub fn update_resident_telegram(
        &self,
        chat_id: &str,
        branch_id: &str,
        telegram: &ResidentTelegramSettings,
        at_epoch_ms: i64,
    ) -> Result<ResidentRecord, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_telegram_settings(telegram)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = load_in_transaction(&transaction, chat_id, branch_id)?.ok_or_else(|| {
            StoreError::ResidentNotFound {
                chat_id: chat_id.to_owned(),
                branch_id: branch_id.to_owned(),
            }
        })?;
        if current.state == ResidentState::Superseded {
            return Err(StoreError::ResidentAlreadySuperseded {
                chat_id: current.chat_id,
            });
        }
        let changed = transaction.execute(
            "UPDATE residents
             SET telegram_credential_ref = ?3, telegram_bot_username = ?4,
                 telegram_chat_id = ?5, telegram_paired_user_id = ?6,
                 telegram_enabled = ?7, updated_at_epoch_ms = ?8
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![
                chat_id,
                branch_id,
                telegram.telegram_credential_ref,
                telegram.telegram_bot_username,
                telegram.telegram_chat_id,
                telegram.telegram_paired_user_id,
                i64::from(telegram.telegram_enabled),
                at_epoch_ms,
            ],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let record = load_in_transaction(&transaction, chat_id, branch_id)?;
        transaction.commit()?;
        record.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })
    }

    /// Records the long-poll cursor of one bot.
    ///
    /// The write is an upsert so a bot's first successful poll and a cursor
    /// advance take the same path. `last_error` is cleared by passing `None`.
    pub fn set_telegram_poll_state(
        &self,
        bot_key: &str,
        next_offset: i64,
        last_error: Option<&str>,
        at_epoch_ms: i64,
    ) -> Result<(), StoreError> {
        validate_telegram_bot_key(bot_key)?;
        if next_offset < 0 {
            return Err(invalid_value(
                "next_offset",
                "must be a non-negative Telegram update offset",
            ));
        }
        validate_telegram_error(last_error)?;
        validate_epoch_ms("updated_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        connection.execute(
            "INSERT INTO telegram_poll_state(bot_key, next_offset, last_error, updated_at_epoch_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(bot_key) DO UPDATE SET
                 next_offset = excluded.next_offset,
                 last_error = excluded.last_error,
                 updated_at_epoch_ms = excluded.updated_at_epoch_ms",
            params![bot_key, next_offset, last_error, at_epoch_ms],
        )?;
        Ok(())
    }

    /// Reads one bot's poll cursor and the last error, if the bot ever polled.
    pub fn telegram_poll_state(
        &self,
        bot_key: &str,
    ) -> Result<Option<(i64, Option<String>)>, StoreError> {
        validate_telegram_bot_key(bot_key)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        Ok(connection
            .query_row(
                "SELECT next_offset, last_error FROM telegram_poll_state WHERE bot_key = ?1",
                params![bot_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Queues one Telegram delivery.
    ///
    /// The text bound is enforced before the insert, so an oversized answer can
    /// never reach the table. A duplicate `delivery_id` is refused by the
    /// primary key instead of silently replacing a queued message.
    pub fn enqueue(&self, row: &NewTelegramDelivery) -> Result<(), StoreError> {
        validate_identifier("delivery_id", &row.delivery_id)?;
        validate_telegram_bot_key(&row.bot_key)?;
        validate_telegram_chat_id(&row.chat_id)?;
        validate_telegram_text(&row.text)?;
        validate_epoch_ms("next_attempt_at_epoch_ms", row.next_attempt_at_epoch_ms)?;
        validate_epoch_ms("created_at_epoch_ms", row.created_at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        connection.execute(
            "INSERT INTO telegram_delivery(
                 delivery_id, bot_key, chat_id, text, attempts,
                 next_attempt_at_epoch_ms, created_at_epoch_ms, state, last_error
             ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, NULL)",
            params![
                row.delivery_id,
                row.bot_key,
                row.chat_id,
                row.text,
                row.next_attempt_at_epoch_ms,
                row.created_at_epoch_ms,
                TelegramDeliveryState::Pending.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Reads the deliveries that are due at `now_epoch_ms`, oldest first.
    ///
    /// The scan is bounded by the caller's `limit` and by
    /// [`MAX_TELEGRAM_DELIVERY_PAGE`], so one poll can never load an unbounded
    /// backlog into memory.
    pub fn due(
        &self,
        now_epoch_ms: i64,
        limit: usize,
    ) -> Result<Vec<TelegramDeliveryRow>, StoreError> {
        validate_epoch_ms("now_epoch_ms", now_epoch_ms)?;
        let limit = i64::try_from(limit.min(MAX_TELEGRAM_DELIVERY_PAGE))
            .map_err(|_| StoreError::InvalidStoredData)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {TELEGRAM_DELIVERY_COLUMNS} FROM telegram_delivery
             WHERE state = 'pending' AND next_attempt_at_epoch_ms <= ?1
             ORDER BY next_attempt_at_epoch_ms, created_at_epoch_ms, rowid
             LIMIT ?2"
        ))?;
        let rows = statement
            .query_map(params![now_epoch_ms, limit], TelegramDeliveryDbRow::read)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(TelegramDeliveryDbRow::into_row)
            .collect()
    }

    /// Marks one pending delivery as delivered.
    ///
    /// `at_epoch_ms` is stored in `next_attempt_at_epoch_ms`: a terminal row is
    /// never due again, so the column records when the transition happened.
    pub fn mark_delivered(&self, delivery_id: &str, at_epoch_ms: i64) -> Result<(), StoreError> {
        validate_identifier("delivery_id", delivery_id)?;
        validate_epoch_ms("at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE telegram_delivery
             SET state = ?3, last_error = NULL, next_attempt_at_epoch_ms = ?2
             WHERE delivery_id = ?1 AND state = 'pending'",
            params![
                delivery_id,
                at_epoch_ms,
                TelegramDeliveryState::Delivered.as_str()
            ],
        )?;
        ensure_delivery_updated(changed, delivery_id)
    }

    /// Reschedules one pending delivery after a retryable failure.
    ///
    /// `attempts` is the total attempt count after this failure and must stay
    /// within [`MAX_TELEGRAM_ATTEMPTS`]; beyond the bound the caller marks the
    /// row failed instead of extending the backoff forever.
    pub fn mark_retry(
        &self,
        delivery_id: &str,
        attempts: u32,
        next_attempt_at_epoch_ms: i64,
        last_error: &str,
    ) -> Result<(), StoreError> {
        validate_identifier("delivery_id", delivery_id)?;
        if attempts == 0 || attempts > MAX_TELEGRAM_ATTEMPTS {
            return Err(invalid_value(
                "attempts",
                format!("must be between 1 and {MAX_TELEGRAM_ATTEMPTS}"),
            ));
        }
        validate_epoch_ms("next_attempt_at_epoch_ms", next_attempt_at_epoch_ms)?;
        validate_telegram_error(Some(last_error))?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE telegram_delivery
             SET attempts = ?2, next_attempt_at_epoch_ms = ?3, last_error = ?4
             WHERE delivery_id = ?1 AND state = 'pending'",
            params![
                delivery_id,
                i64::from(attempts),
                next_attempt_at_epoch_ms,
                last_error
            ],
        )?;
        ensure_delivery_updated(changed, delivery_id)
    }

    /// Marks one pending delivery as permanently failed.
    pub fn mark_failed(&self, delivery_id: &str, last_error: &str) -> Result<(), StoreError> {
        validate_identifier("delivery_id", delivery_id)?;
        validate_telegram_error(Some(last_error))?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE telegram_delivery
             SET state = ?3, last_error = ?2
             WHERE delivery_id = ?1 AND state = 'pending'",
            params![
                delivery_id,
                last_error,
                TelegramDeliveryState::Failed.as_str()
            ],
        )?;
        ensure_delivery_updated(changed, delivery_id)
    }

    /// Deletes delivered rows whose terminal transition predates the bound.
    ///
    /// Failed rows are kept: they are the only evidence of a message the user
    /// never received, so retention removes them explicitly, not by age here.
    pub fn prune_delivered(&self, older_than_epoch_ms: i64) -> Result<usize, StoreError> {
        validate_epoch_ms("older_than_epoch_ms", older_than_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        Ok(connection.execute(
            "DELETE FROM telegram_delivery
             WHERE state = 'delivered' AND next_attempt_at_epoch_ms < ?1",
            params![older_than_epoch_ms],
        )?)
    }

    /// Replaces the mode of an existing Chat stream.
    ///
    /// SQLite cannot add a CHECK constraint by `ALTER TABLE`, so the `'chat'`
    /// and `'resident'` vocabulary is enforced here for every write.
    pub fn set_stream_mode(
        &self,
        chat_id: &str,
        branch_id: &str,
        mode: &str,
    ) -> Result<(), StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_chat_mode(mode)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE chat_streams SET mode = ?3 WHERE chat_id = ?1 AND branch_id = ?2",
            params![chat_id, branch_id, mode],
        )?;
        if changed == 0 {
            return Err(StoreError::UnknownHistoryStream);
        }
        Ok(())
    }

    /// Reads the validated stream mode, or `None` when the stream is absent.
    pub fn stream_mode(
        &self,
        chat_id: &str,
        branch_id: &str,
    ) -> Result<Option<String>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mode = connection
            .query_row(
                "SELECT mode FROM chat_streams WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(mode) = &mode {
            validate_chat_mode(mode)?;
        }
        Ok(mode)
    }
}

/// Maximum deliveries one due scan returns, regardless of the caller's limit.
const MAX_TELEGRAM_DELIVERY_PAGE: usize = 500;

/// Canonical column order for every delivery read in this module.
const TELEGRAM_DELIVERY_COLUMNS: &str = "delivery_id, bot_key, chat_id, text, attempts, \
     next_attempt_at_epoch_ms, created_at_epoch_ms, state, last_error";

/// Raw delivery row shape; the state string is converted outside the closure.
struct TelegramDeliveryDbRow {
    delivery_id: String,
    bot_key: String,
    chat_id: String,
    text: String,
    attempts: i64,
    next_attempt_at_epoch_ms: i64,
    created_at_epoch_ms: i64,
    state: String,
    last_error: Option<String>,
}

impl TelegramDeliveryDbRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            delivery_id: row.get(0)?,
            bot_key: row.get(1)?,
            chat_id: row.get(2)?,
            text: row.get(3)?,
            attempts: row.get(4)?,
            next_attempt_at_epoch_ms: row.get(5)?,
            created_at_epoch_ms: row.get(6)?,
            state: row.get(7)?,
            last_error: row.get(8)?,
        })
    }

    fn into_row(self) -> Result<TelegramDeliveryRow, StoreError> {
        Ok(TelegramDeliveryRow {
            delivery_id: self.delivery_id,
            bot_key: self.bot_key,
            chat_id: self.chat_id,
            text: self.text,
            attempts: u32::try_from(self.attempts).map_err(|_| StoreError::InvalidStoredData)?,
            next_attempt_at_epoch_ms: self.next_attempt_at_epoch_ms,
            created_at_epoch_ms: self.created_at_epoch_ms,
            state: TelegramDeliveryState::parse(&self.state)?,
            last_error: self.last_error,
        })
    }
}

/// Rejects a settlement that did not affect a pending delivery row.
///
/// The shared error enum has no delivery-specific variant, so the refusal names
/// the field that failed instead of inventing a misleading queue error.
fn ensure_delivery_updated(changed: usize, delivery_id: &str) -> Result<(), StoreError> {
    if changed == 0 {
        return Err(invalid_value(
            "delivery_id",
            format!("has no pending delivery row for '{delivery_id}'"),
        ));
    }
    Ok(())
}

/// Shared read used inside and outside a transaction.
pub(super) fn load_in_transaction(
    transaction: &Transaction<'_>,
    chat_id: &str,
    branch_id: &str,
) -> Result<Option<ResidentRecord>, StoreError> {
    let row = transaction
        .query_row(
            &format!(
                "SELECT {RESIDENT_COLUMNS} FROM residents WHERE chat_id = ?1 AND branch_id = ?2"
            ),
            params![chat_id, branch_id],
            ResidentRow::read,
        )
        .optional()?;
    row.map(ResidentRow::into_record).transpose()
}

/// Rejects an update that did not affect the addressed Resident row.
pub(super) fn ensure_updated(
    changed: usize,
    chat_id: &str,
    branch_id: &str,
) -> Result<(), StoreError> {
    if changed == 0 {
        return Err(StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        });
    }
    Ok(())
}

fn validate_budget(daily_budget_micros: Option<i64>) -> Result<(), StoreError> {
    match daily_budget_micros {
        Some(value) if value < 0 => Err(invalid_value(
            "daily_budget_micros",
            "must be a non-negative micro-dollar amount",
        )),
        _ => Ok(()),
    }
}

fn validate_retry_limit(provider_retry_limit: u32) -> Result<(), StoreError> {
    if provider_retry_limit == 0 {
        Err(invalid_value(
            "provider_retry_limit",
            "must be at least one failed pass",
        ))
    } else {
        Ok(())
    }
}

fn validate_chat_mode(mode: &str) -> Result<(), StoreError> {
    if matches!(mode, "chat" | "resident") {
        Ok(())
    } else {
        Err(invalid_value(
            "chat_streams.mode",
            "must be 'chat' or 'resident'",
        ))
    }
}

/// Verifies that a restart's source mapping covers every source exactly once.
///
/// The check runs before any write, so an incomplete, duplicated or missing
/// mapping can never leave a new Run with half its triggers.
fn validate_source_mapping(
    sources: &[super::model::ResidentSource],
    mappings: &[super::model::ResidentSourceIdMapping],
) -> Result<(), StoreError> {
    if mappings.len() != sources.len() {
        return Err(StoreError::ResidentSourceMappingInvalid {
            reason: format!(
                "the mapping has {} entries for {} sources",
                mappings.len(),
                sources.len()
            ),
        });
    }
    let mut seen_old = std::collections::HashSet::with_capacity(mappings.len());
    let mut seen_new = std::collections::HashSet::with_capacity(mappings.len());
    for mapping in mappings {
        validate_identifier("source_id", &mapping.old_source_id)?;
        validate_identifier("source_id", &mapping.new_source_id)?;
        if !seen_old.insert(mapping.old_source_id.as_str()) {
            return Err(StoreError::ResidentSourceMappingInvalid {
                reason: format!("source '{}' is mapped twice", mapping.old_source_id),
            });
        }
        if !seen_new.insert(mapping.new_source_id.as_str()) {
            return Err(StoreError::ResidentSourceMappingInvalid {
                reason: format!("new source id '{}' is used twice", mapping.new_source_id),
            });
        }
    }
    for source in sources {
        if !seen_old.contains(source.source_id.as_str()) {
            return Err(StoreError::ResidentSourceMappingInvalid {
                reason: format!("source '{}' has no new identity", source.source_id),
            });
        }
    }
    Ok(())
}

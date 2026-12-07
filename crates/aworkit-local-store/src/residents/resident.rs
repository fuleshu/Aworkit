//! Resident record lifecycle, settings, pass bookkeeping, and stream mode.
//!
//! These operations change one Resident row (and, for completion, the queue and
//! source rows the terminal state governs) in a single transaction. They never
//! touch canonical semantic events and never inspect or hold a caller's work.

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::{
    ResidentStore,
    model::{
        CreateResidentRequest, PauseReason, ResidentRecord, ResidentState, RestartOutcome,
        RestartResidentRequest, invalid_value, normalize_resident_prompt, validate_epoch_ms,
        validate_identifier, validate_local_day, validate_pass_outcome, validate_pause_detail,
        validate_title,
    },
};
use crate::StoreError;

/// Canonical column order for every Resident read in this module.
pub(super) const RESIDENT_COLUMNS: &str = "chat_id, branch_id, title, workflow_id, project_id, \
     state, pause_reason, pause_detail, provider_failure_streak, daily_budget_micros, \
     provider_retry_limit, created_at_epoch_ms, updated_at_epoch_ms, \
     last_pass_started_at_epoch_ms, last_pass_finished_at_epoch_ms, last_pass_outcome, \
     usage_cursor_sequence, budget_warning_day, unpriced_usage, prompt";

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
                 created_at_epoch_ms, updated_at_epoch_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle', NULL, NULL, 0, ?6, ?7, ?8, ?9, ?9)",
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
                 last_pass_outcome, usage_cursor_sequence, budget_warning_day, unpriced_usage
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle', NULL, NULL, 0, ?6, ?7, ?8, ?9, ?9,
                       NULL, NULL, NULL, 0, ?10, ?11)",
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

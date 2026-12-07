//! Atomic admission, coalescing, dequeue, settlement, and crash recovery.
//!
//! Every admission is one `BEGIN IMMEDIATE` transaction: idempotent replay,
//! group-key supersede (with watch-path merge), pending-depth check, and insert
//! either all happen or none do. A refusal therefore never leaves a partial
//! queue write behind.

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value};

use super::{
    ResidentStore,
    model::{
        AdmitError, AdmitOutcome, InterruptedRecovery, NewQueueItem, PENDING_QUEUE_LIMIT,
        QueueItem, QueueOrigin, QueueSnapshot, QueueStatus, ResidentState, invalid_value,
        validate_epoch_ms, validate_group_key, validate_identifier, validate_payload,
        validate_prompt,
    },
    resident::{ensure_updated, load_in_transaction},
};
use crate::StoreError;

/// Maximum retained assistant result text, matching the prompt bound.
const MAX_RESULT_BYTES: usize = 64 * 1024;
/// Maximum accepted callback URL length.
const MAX_CALLBACK_URL_BYTES: usize = 2048;
/// Maximum accepted idempotency key length.
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 256;

const QUEUE_COLUMNS: &str = "item_id, chat_id, branch_id, source_id, origin, group_key, prompt, \
     payload, status, superseded_by, prompt_id, idempotency_key, callback_url, \
     created_at_epoch_ms, started_at_epoch_ms, finished_at_epoch_ms, result_text, \
     result_sequence_start, result_sequence_end, error";

struct QueueRow {
    item_id: String,
    chat_id: String,
    branch_id: String,
    source_id: Option<String>,
    origin: String,
    group_key: Option<String>,
    prompt: String,
    payload: String,
    status: String,
    superseded_by: Option<String>,
    prompt_id: Option<String>,
    idempotency_key: Option<String>,
    callback_url: Option<String>,
    created_at_epoch_ms: i64,
    started_at_epoch_ms: Option<i64>,
    finished_at_epoch_ms: Option<i64>,
    result_text: Option<String>,
    result_sequence_start: Option<i64>,
    result_sequence_end: Option<i64>,
    error: Option<String>,
}

impl QueueRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            item_id: row.get(0)?,
            chat_id: row.get(1)?,
            branch_id: row.get(2)?,
            source_id: row.get(3)?,
            origin: row.get(4)?,
            group_key: row.get(5)?,
            prompt: row.get(6)?,
            payload: row.get(7)?,
            status: row.get(8)?,
            superseded_by: row.get(9)?,
            prompt_id: row.get(10)?,
            idempotency_key: row.get(11)?,
            callback_url: row.get(12)?,
            created_at_epoch_ms: row.get(13)?,
            started_at_epoch_ms: row.get(14)?,
            finished_at_epoch_ms: row.get(15)?,
            result_text: row.get(16)?,
            result_sequence_start: row.get(17)?,
            result_sequence_end: row.get(18)?,
            error: row.get(19)?,
        })
    }

    fn into_item(self) -> Result<QueueItem, StoreError> {
        Ok(QueueItem {
            item_id: self.item_id,
            chat_id: self.chat_id,
            branch_id: self.branch_id,
            source_id: self.source_id,
            origin: QueueOrigin::parse(&self.origin)?,
            group_key: self.group_key,
            prompt: self.prompt,
            payload: serde_json::from_str(&self.payload)?,
            status: QueueStatus::parse(&self.status)?,
            superseded_by: self.superseded_by,
            prompt_id: self.prompt_id,
            idempotency_key: self.idempotency_key,
            callback_url: self.callback_url,
            created_at_epoch_ms: self.created_at_epoch_ms,
            started_at_epoch_ms: self.started_at_epoch_ms,
            finished_at_epoch_ms: self.finished_at_epoch_ms,
            result_text: self.result_text,
            result_sequence_start: self
                .result_sequence_start
                .map(u64::try_from)
                .transpose()
                .map_err(|_| StoreError::InvalidStoredData)?,
            result_sequence_end: self
                .result_sequence_end
                .map(u64::try_from)
                .transpose()
                .map_err(|_| StoreError::InvalidStoredData)?,
            error: self.error,
        })
    }
}

impl ResidentStore {
    /// Admits one prompt through the single coalescing operation.
    ///
    /// The new item and the supersede of older pending group members commit
    /// together. A full queue refuses before inserting. A replayed
    /// `idempotency_key` returns the original prompt and does not supersede or
    /// insert anything.
    pub fn admit(&self, item: &NewQueueItem) -> Result<AdmitOutcome, AdmitError> {
        validate_admission(item).map_err(AdmitError::from_store)?;
        let mut payload = item.payload.clone();

        let _lease = self.gate.shared()?;
        let mut connection = self
            .lock_connection()
            .map_err(|error| AdmitError::Store(error))?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::Sql)?;

        if let Some(idempotency_key) = &item.idempotency_key {
            let existing = transaction
                .query_row(
                    &format!(
                        "SELECT {QUEUE_COLUMNS} FROM resident_queue
                         WHERE chat_id = ?1 AND idempotency_key = ?2"
                    ),
                    params![item.chat_id, idempotency_key],
                    QueueRow::read,
                )
                .optional()?;
            if let Some(existing) = existing {
                let existing = existing.into_item()?;
                transaction.commit()?;
                return Ok(AdmitOutcome {
                    item: existing,
                    superseded_item_ids: Vec::new(),
                    duplicate: true,
                });
            }
        }
        if let Some(prompt_id) = &item.prompt_id {
            let taken: bool = transaction.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM resident_queue WHERE chat_id = ?1 AND prompt_id = ?2
                 )",
                params![item.chat_id, prompt_id],
                |row| row.get(0),
            )?;
            if taken {
                return Err(AdmitError::invalid(
                    "prompt_id",
                    "already exists in this Chat",
                ));
            }
        }
        if load_in_transaction(&transaction, &item.chat_id, &item.branch_id)?.is_none() {
            return Err(AdmitError::Store(StoreError::ResidentNotFound {
                chat_id: item.chat_id.clone(),
                branch_id: item.branch_id.clone(),
            }));
        }

        let mut superseded = Vec::new();
        if let Some(group_key) = &item.group_key {
            let pending = pending_group(&transaction, item, group_key)?;
            if is_watch_group(group_key) {
                let merged = merge_watch_payload(&payload, pending.iter().map(|(_, p)| p))?;
                payload = merged;
            }
            for (pending_id, _) in &pending {
                let changed = transaction.execute(
                    "UPDATE resident_queue
                     SET status = 'superseded', superseded_by = ?3
                     WHERE item_id = ?1 AND status = 'pending'",
                    params![pending_id, item.chat_id, item.item_id],
                )?;
                ensure_item_updated(changed, pending_id)?;
                superseded.push(pending_id.clone());
            }
        }
        let payload = serde_json::to_string(&payload)?;
        let pending_count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'",
            params![item.chat_id, item.branch_id],
            |row| row.get(0),
        )?;
        if pending_count >= i64::from(PENDING_QUEUE_LIMIT) {
            return Err(AdmitError::QueueFull {
                limit: PENDING_QUEUE_LIMIT,
            });
        }
        transaction.execute(
            "INSERT INTO resident_queue(
                 item_id, chat_id, branch_id, source_id, origin, group_key,
                 prompt, payload, status, prompt_id, idempotency_key, callback_url,
                 created_at_epoch_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11, ?12)",
            params![
                item.item_id,
                item.chat_id,
                item.branch_id,
                item.source_id,
                item.origin.as_str(),
                item.group_key,
                item.prompt,
                payload,
                item.prompt_id,
                item.idempotency_key,
                item.callback_url,
                item.created_at_epoch_ms,
            ],
        )?;
        let inserted = load_item_in_transaction(&transaction, &item.item_id)?.ok_or_else(|| {
            AdmitError::Store(StoreError::ResidentQueueItemNotFound {
                item_id: item.item_id.clone(),
            })
        })?;
        let inserted = inserted.into_item()?;
        transaction.commit()?;
        Ok(AdmitOutcome {
            item: inserted,
            superseded_item_ids: superseded,
            duplicate: false,
        })
    }

    /// Returns the oldest pending prompt without changing any row.
    pub fn next_pending(
        &self,
        chat_id: &str,
        branch_id: &str,
    ) -> Result<Option<QueueItem>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let row = connection
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM resident_queue
                     WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'
                     ORDER BY created_at_epoch_ms, rowid LIMIT 1"
                ),
                params![chat_id, branch_id],
                QueueRow::read,
            )
            .optional()?;
        row.map(QueueRow::into_item).transpose()
    }

    /// Claims the oldest pending prompt for one pass.
    ///
    /// Returns `None` when the Resident is not idle or when any item is already
    /// running, so two passes can never overlap for one Resident. The item and
    /// Resident transition commit together.
    pub fn claim_next(
        &self,
        chat_id: &str,
        branch_id: &str,
        at_epoch_ms: i64,
    ) -> Result<Option<QueueItem>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("started_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let resident = load_in_transaction(&transaction, chat_id, branch_id)?.ok_or_else(|| {
            StoreError::ResidentNotFound {
                chat_id: chat_id.to_owned(),
                branch_id: branch_id.to_owned(),
            }
        })?;
        if resident.state != ResidentState::Idle {
            transaction.commit()?;
            return Ok(None);
        }
        let running_count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'running'",
            params![chat_id, branch_id],
            |row| row.get(0),
        )?;
        if running_count > 0 {
            transaction.commit()?;
            return Ok(None);
        }
        let row = transaction
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM resident_queue
                     WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'
                     ORDER BY created_at_epoch_ms, rowid LIMIT 1"
                ),
                params![chat_id, branch_id],
                QueueRow::read,
            )
            .optional()?;
        let Some(row) = row else {
            transaction.commit()?;
            return Ok(None);
        };
        let item = row.into_item()?;
        let changed = transaction.execute(
            "UPDATE resident_queue
             SET status = 'running', started_at_epoch_ms = ?2
             WHERE item_id = ?1 AND status = 'pending'",
            params![item.item_id, at_epoch_ms],
        )?;
        ensure_item_updated(changed, &item.item_id)?;
        let changed = transaction.execute(
            "UPDATE residents SET state = 'running', last_pass_started_at_epoch_ms = ?3,
                 updated_at_epoch_ms = ?3
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![chat_id, branch_id, at_epoch_ms],
        )?;
        ensure_updated(changed, chat_id, branch_id)?;
        let claimed = load_item_in_transaction(&transaction, &item.item_id)?;
        transaction.commit()?;
        claimed
            .map(QueueRow::into_item)
            .transpose()
            .map_err(StoreError::from)
    }

    /// Settles a running item with its terminal status and result.
    ///
    /// Only `completed`, `failed`, `superseded`, `dropped` and `cancelled` are
    /// accepted here; pending items are settled by admission or clearing.
    pub fn finish_item(
        &self,
        item_id: &str,
        status: QueueStatus,
        result_text: Option<&str>,
        sequences: Option<(u64, u64)>,
        error: Option<&str>,
        at_epoch_ms: i64,
    ) -> Result<QueueItem, StoreError> {
        validate_identifier("item_id", item_id)?;
        if !status.is_terminal() {
            return Err(invalid_value("status", "must be a terminal queue status"));
        }
        if let Some(result_text) = result_text {
            if result_text.len() > MAX_RESULT_BYTES {
                return Err(invalid_value(
                    "result_text",
                    format!("must be at most {MAX_RESULT_BYTES} bytes"),
                ));
            }
        }
        let (sequence_start, sequence_end) = match sequences {
            Some((start, end)) if start <= end => (
                Some(i64::try_from(start).map_err(|_| StoreError::InvalidStoredData)?),
                Some(i64::try_from(end).map_err(|_| StoreError::InvalidStoredData)?),
            ),
            Some(_) => {
                return Err(invalid_value(
                    "sequences",
                    "start must not be greater than end",
                ));
            }
            None => (None, None),
        };
        validate_epoch_ms("finished_at_epoch_ms", at_epoch_ms)?;
        if let Some(error) = error {
            if error.len() > MAX_RESULT_BYTES {
                return Err(invalid_value(
                    "error",
                    format!("must be at most {MAX_RESULT_BYTES} bytes"),
                ));
            }
        }

        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE resident_queue
             SET status = ?2, result_text = ?3, result_sequence_start = ?4,
                 result_sequence_end = ?5, error = ?6, finished_at_epoch_ms = ?7
             WHERE item_id = ?1 AND status = 'running'",
            params![
                item_id,
                status.as_str(),
                result_text,
                sequence_start,
                sequence_end,
                error,
                at_epoch_ms,
            ],
        )?;
        if changed == 0 {
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM resident_queue WHERE item_id = ?1)",
                params![item_id],
                |row| row.get(0),
            )?;
            return if exists {
                Err(StoreError::ResidentQueueItemNotRunning {
                    item_id: item_id.to_owned(),
                })
            } else {
                Err(StoreError::ResidentQueueItemNotFound {
                    item_id: item_id.to_owned(),
                })
            };
        }
        let finished = load_item_in_transaction(&transaction, item_id)?;
        transaction.commit()?;
        finished
            .map(QueueRow::into_item)
            .transpose()
            .map_err(StoreError::from)?
            .ok_or_else(|| StoreError::ResidentQueueItemNotFound {
                item_id: item_id.to_owned(),
            })
    }

    /// Drops only `pending` prompts, optionally restricted to one origin.
    ///
    /// A running pass is never touched. Returns the number of dropped rows.
    pub fn clear_pending(
        &self,
        chat_id: &str,
        branch_id: &str,
        origin: Option<QueueOrigin>,
        at_epoch_ms: i64,
    ) -> Result<u64, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("finished_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let dropped = match origin {
            Some(origin) => connection.execute(
                "UPDATE resident_queue
                 SET status = 'dropped', finished_at_epoch_ms = ?4
                 WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending' AND origin = ?3",
                params![chat_id, branch_id, origin.as_str(), at_epoch_ms],
            )?,
            None => connection.execute(
                "UPDATE resident_queue
                 SET status = 'dropped', finished_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'",
                params![chat_id, branch_id, at_epoch_ms],
            )?,
        };
        Ok(u64::try_from(dropped).map_err(|_| StoreError::InvalidStoredData)?)
    }

    /// Reads the running item and all pending items in dispatch order.
    pub fn queue_snapshot(
        &self,
        chat_id: &str,
        branch_id: &str,
    ) -> Result<QueueSnapshot, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let running = connection
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM resident_queue
                     WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'running'
                     ORDER BY started_at_epoch_ms, rowid LIMIT 1"
                ),
                params![chat_id, branch_id],
                QueueRow::read,
            )
            .optional()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {QUEUE_COLUMNS} FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'pending'
             ORDER BY created_at_epoch_ms, rowid"
        ))?;
        let rows = statement
            .query_map(params![chat_id, branch_id], QueueRow::read)?
            .collect::<Result<Vec<_>, _>>()?;
        let pending = rows
            .into_iter()
            .map(QueueRow::into_item)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(QueueSnapshot {
            pending_count: u32::try_from(pending.len())
                .map_err(|_| StoreError::InvalidStoredData)?,
            running: running.map(QueueRow::into_item).transpose()?,
            pending,
        })
    }

    /// Reads one queue row by its durable item identity.
    ///
    /// The prompt-status route and the Supervisor's settlement tests read one
    /// row without scanning the queue; the item identity is unique across the
    /// store.
    pub fn get_item(&self, item_id: &str) -> Result<Option<QueueItem>, StoreError> {
        validate_identifier("item_id", item_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let row = connection
            .query_row(
                &format!("SELECT {QUEUE_COLUMNS} FROM resident_queue WHERE item_id = ?1"),
                params![item_id],
                QueueRow::read,
            )
            .optional()?;
        row.map(QueueRow::into_item).transpose()
    }

    /// Looks up one prompt by its stable `prompt_id` inside a Chat.
    pub fn get_prompt(
        &self,
        chat_id: &str,
        prompt_id: &str,
    ) -> Result<Option<QueueItem>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("prompt_id", prompt_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let row = connection
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM resident_queue
                     WHERE chat_id = ?1 AND prompt_id = ?2"
                ),
                params![chat_id, prompt_id],
                QueueRow::read,
            )
            .optional()?;
        row.map(QueueRow::into_item).transpose()
    }

    /// Resolves crash residue without replaying any pass.
    ///
    /// Every `running` item becomes `failed` with error `interrupted`. Crash
    /// residue is either a Resident row left `running` or a queue item left
    /// `running`, so a newly failed item also pauses an `idle` Resident. An
    /// already paused Resident keeps its existing reason, and a completed
    /// Resident stays terminal. Committed conversation events are untouched.
    pub fn recover_interrupted(
        &self,
        chat_id: &str,
        branch_id: &str,
        at_epoch_ms: i64,
    ) -> Result<InterruptedRecovery, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("finished_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let resident = load_in_transaction(&transaction, chat_id, branch_id)?;
        let resident = resident.ok_or_else(|| StoreError::ResidentNotFound {
            chat_id: chat_id.to_owned(),
            branch_id: branch_id.to_owned(),
        })?;
        let mut statement = transaction.prepare(
            "SELECT item_id FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'running'
             ORDER BY rowid",
        )?;
        let failed_item_ids = statement
            .query_map(params![chat_id, branch_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        if !failed_item_ids.is_empty() {
            transaction.execute(
                "UPDATE resident_queue
                 SET status = 'failed', error = 'interrupted', finished_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2 AND status = 'running'",
                params![chat_id, branch_id, at_epoch_ms],
            )?;
        }
        let resident_paused = match resident.state {
            ResidentState::Running => true,
            ResidentState::Idle => !failed_item_ids.is_empty(),
            ResidentState::Paused | ResidentState::Completed | ResidentState::Superseded => false,
        };
        if resident_paused {
            transaction.execute(
                "UPDATE residents
                 SET state = 'paused', pause_reason = 'interrupted',
                     pause_detail = 'the application stopped in the middle of a pass',
                     updated_at_epoch_ms = ?3
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![chat_id, branch_id, at_epoch_ms],
            )?;
        }
        transaction.commit()?;
        Ok(InterruptedRecovery {
            failed_item_ids,
            resident_paused,
        })
    }

    /// Retains at most `keep` terminal prompts and none older than
    /// `max_age_ms`, whichever bound ends first.
    ///
    /// Only settled rows are removed: a pending or running pass is never
    /// touched, and the canonical conversation is not evidence this table
    /// owns. Returns how many rows were removed.
    pub fn prune_terminal(
        &self,
        chat_id: &str,
        branch_id: &str,
        keep: u32,
        max_age_ms: i64,
        at_epoch_ms: i64,
    ) -> Result<u64, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_epoch_ms("at_epoch_ms", at_epoch_ms)?;
        if max_age_ms < 0 {
            return Err(invalid_value("max_age_ms", "must be non-negative"));
        }
        let cutoff = at_epoch_ms.saturating_sub(max_age_ms);
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let removed = connection.execute(
            "DELETE FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2
               AND status IN ('completed', 'failed', 'superseded', 'dropped', 'cancelled')
               AND (
                 (finished_at_epoch_ms IS NOT NULL AND finished_at_epoch_ms < ?3)
                 OR item_id NOT IN (
                   SELECT item_id FROM resident_queue
                   WHERE chat_id = ?1 AND branch_id = ?2
                     AND status IN ('completed', 'failed', 'superseded', 'dropped', 'cancelled')
                   ORDER BY COALESCE(finished_at_epoch_ms, created_at_epoch_ms) DESC, rowid DESC
                   LIMIT ?4
                 )
               )",
            params![chat_id, branch_id, cutoff, i64::from(keep)],
        )?;
        Ok(u64::try_from(removed).unwrap_or(u64::MAX))
    }

    /// The most recent settled prompts that asked for a callback.
    ///
    /// Terminal prompts are the only rows a callback can describe, so this is
    /// the whole input of the delivery scan. Ordered newest first and bounded
    /// by `limit`.
    pub fn terminal_with_callback(
        &self,
        chat_id: &str,
        branch_id: &str,
        limit: u32,
    ) -> Result<Vec<QueueItem>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {QUEUE_COLUMNS} FROM resident_queue
             WHERE chat_id = ?1 AND branch_id = ?2 AND callback_url IS NOT NULL
               AND status IN ('completed', 'failed', 'superseded', 'dropped', 'cancelled')
             ORDER BY COALESCE(finished_at_epoch_ms, created_at_epoch_ms) DESC, rowid DESC
             LIMIT ?3"
        ))?;
        let rows = statement
            .query_map(
                params![chat_id, branch_id, i64::from(limit)],
                QueueRow::read,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(QueueRow::into_item)
            .collect::<Result<Vec<_>, _>>()
    }
}

/// Validates everything admission can reject before a transaction starts.
fn validate_admission(item: &NewQueueItem) -> Result<(), StoreError> {
    validate_identifier("item_id", &item.item_id)?;
    validate_identifier("chat_id", &item.chat_id)?;
    validate_identifier("branch_id", &item.branch_id)?;
    if let Some(source_id) = &item.source_id {
        validate_identifier("source_id", source_id)?;
    }
    validate_group_key(item.group_key.as_deref())?;
    validate_prompt(&item.prompt)?;
    validate_payload(&item.payload)?;
    validate_epoch_ms("created_at_epoch_ms", item.created_at_epoch_ms)?;
    if let Some(prompt_id) = &item.prompt_id {
        validate_identifier("prompt_id", prompt_id)?;
    }
    if let Some(key) = &item.idempotency_key {
        validate_bounded_text("idempotency_key", key, MAX_IDEMPOTENCY_KEY_BYTES)?;
    }
    if let Some(url) = &item.callback_url {
        validate_bounded_text("callback_url", url, MAX_CALLBACK_URL_BYTES)?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(invalid_value(
                "callback_url",
                "must start with http:// or https://",
            ));
        }
    }
    if is_watch_group(item.group_key.as_deref().unwrap_or_default()) {
        // A watch item must be mergeable, not merely carry a watch-shaped key.
        watch_arrays(&item.payload)?;
    }
    Ok(())
}

fn validate_bounded_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), StoreError> {
    if value.is_empty() || value.len() > max_bytes || value.contains('\0') {
        return Err(invalid_value(
            field,
            format!("must be 1-{max_bytes} bytes without NUL"),
        ));
    }
    Ok(())
}

fn is_watch_group(group_key: &str) -> bool {
    group_key.starts_with("watch:")
}

/// Pending rows that share a group key, with their payloads for watch merging.
fn pending_group(
    transaction: &Transaction<'_>,
    item: &NewQueueItem,
    group_key: &str,
) -> Result<Vec<(String, Value)>, StoreError> {
    let mut statement = transaction.prepare(
        "SELECT item_id, payload FROM resident_queue
         WHERE chat_id = ?1 AND group_key = ?2 AND status = 'pending'
         ORDER BY created_at_epoch_ms, rowid",
    )?;
    let rows = statement
        .query_map(params![item.chat_id, group_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(item_id, payload)| {
            Ok((
                item_id,
                serde_json::from_str(&payload).map_err(StoreError::Json)?,
            ))
        })
        .collect()
}

/// Unions watch paths and events from superseded items into the new payload.
///
/// New-item entries stay first; earlier entries are appended only when absent,
/// so no path or event observed by an earlier admission is lost.
fn merge_watch_payload<'a>(
    new_payload: &Value,
    existing: impl Iterator<Item = &'a Value>,
) -> Result<Value, StoreError> {
    let (mut paths, mut events) = watch_arrays(new_payload)?;
    for payload in existing {
        let (old_paths, old_events) = watch_arrays(payload)?;
        append_unique(&mut paths, old_paths);
        append_unique(&mut events, old_events);
    }
    let mut object = match new_payload {
        Value::Object(object) => object.clone(),
        _ => Map::new(),
    };
    object.insert("kind".into(), Value::String("watch".into()));
    object.insert("paths".into(), Value::Array(paths));
    object.insert("events".into(), Value::Array(events));
    Ok(Value::Object(object))
}

/// Extracts the watch `paths` and `events` arrays from one payload.
fn watch_arrays(payload: &Value) -> Result<(Vec<Value>, Vec<Value>), StoreError> {
    if payload.get("kind").and_then(Value::as_str) != Some("watch") {
        return Err(invalid_value(
            "payload.kind",
            "must be 'watch' for a watch-group admission",
        ));
    }
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_value("payload.paths", "must be an array"))?
        .clone();
    if !paths.iter().all(Value::is_string) {
        return Err(invalid_value("payload.paths", "must contain only strings"));
    }
    let events = match payload.get("events") {
        Some(events) => events
            .as_array()
            .ok_or_else(|| invalid_value("payload.events", "must be an array"))?
            .clone(),
        None => Vec::new(),
    };
    Ok((paths, events))
}

fn append_unique(target: &mut Vec<Value>, source: Vec<Value>) {
    for value in source {
        if !target.contains(&value) {
            target.push(value);
        }
    }
}

/// Reads one item inside a transaction.
fn load_item_in_transaction(
    transaction: &Transaction<'_>,
    item_id: &str,
) -> Result<Option<QueueRow>, StoreError> {
    Ok(transaction
        .query_row(
            &format!("SELECT {QUEUE_COLUMNS} FROM resident_queue WHERE item_id = ?1"),
            params![item_id],
            QueueRow::read,
        )
        .optional()?)
}

/// Rejects a queue update that lost its precondition inside the transaction.
fn ensure_item_updated(changed: usize, item_id: &str) -> Result<(), StoreError> {
    if changed == 0 {
        return Err(StoreError::ResidentQueueItemNotRunning {
            item_id: item_id.to_owned(),
        });
    }
    Ok(())
}

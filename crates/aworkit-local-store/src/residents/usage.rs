//! Per-day Resident cost, pass counting, and the accounting cursor.
//!
//! Accounting reads the committed canonical stream: a model call is priced from
//! its own `span.usage` evidence, never from an in-memory counter. The read and
//! the write are separate calls because pricing belongs to the caller, but the
//! write that adds the money and advances the cursor is one transaction guarded
//! by the cursor it expects — so a restart, a retry or a concurrent caller can
//! never count the same model call twice.
//!
//! Limits are telemetry for the budget boundary, never a reason to cancel an
//! in-flight pass.

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use super::{
    ResidentStore,
    model::{
        CommittedUsage, ResidentUsage, UsageAccrual, UsageAccrualRequest, UsageScan, invalid_value,
        validate_epoch_ms, validate_identifier, validate_local_day,
    },
    resident::load_in_transaction,
};
use crate::StoreError;

/// Largest window one scan returns. A long backlog drains over several calls
/// instead of decoding an unbounded slice of history in one transaction.
pub(super) const MAX_USAGE_SCAN_EVENTS: u32 = 500;

/// The canonical event kinds one scan reads.
///
/// `span.usage` is the priced evidence; `message.user` is one accepted pass, so
/// a manual composer pass and a queued pass are counted by the same rule.
const USAGE_KINDS: &str = "'span.usage', 'message.user'";

impl ResidentStore {
    /// Reads one day's accrual, or `None` before the first pass of that day.
    pub fn usage_for_day(
        &self,
        chat_id: &str,
        branch_id: &str,
        local_day: &str,
    ) -> Result<Option<ResidentUsage>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_local_day(local_day)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let usage = connection
            .query_row(
                "SELECT chat_id, branch_id, local_day, model_micros, tool_micros, passes
                 FROM resident_usage
                 WHERE chat_id = ?1 AND branch_id = ?2 AND local_day = ?3",
                params![chat_id, branch_id, local_day],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?;
        usage
            .map(
                |(chat_id, branch_id, local_day, model_micros, tool_micros, passes)| {
                    Ok(ResidentUsage {
                        chat_id,
                        branch_id,
                        local_day,
                        model_micros,
                        tool_micros,
                        passes: u32::try_from(passes).map_err(|_| StoreError::InvalidStoredData)?,
                    })
                },
            )
            .transpose()
    }

    /// Reads committed usage evidence strictly after `after_sequence`.
    ///
    /// Returns at most [`MAX_USAGE_SCAN_EVENTS`] events, so the caller can price
    /// a bounded window and advance the cursor to exactly what it read. The
    /// caller supplies the model prices; the store never reads Settings.
    pub fn scan_usage_events(
        &self,
        chat_id: &str,
        branch_id: &str,
        after_sequence: u64,
        limit: u32,
    ) -> Result<UsageScan, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        if limit == 0 || limit > MAX_USAGE_SCAN_EVENTS {
            return Err(invalid_value(
                "limit",
                format!("must be between 1 and {MAX_USAGE_SCAN_EVENTS}"),
            ));
        }
        let cursor = i64::try_from(after_sequence).map_err(|_| StoreError::InvalidStoredData)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT sequence, kind, payload FROM semantic_events
             WHERE chat_id = ?1 AND branch_id = ?2 AND sequence > ?3
               AND kind IN ({USAGE_KINDS})
             ORDER BY sequence
             LIMIT ?4"
        ))?;
        let rows = statement
            .query_map(
                params![chat_id, branch_id, cursor, i64::from(limit)],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let mut scan = UsageScan {
            usage: Vec::new(),
            pass_starts: 0,
            scanned_through: after_sequence,
        };
        for (sequence, kind, payload) in rows {
            let sequence = u64::try_from(sequence).map_err(|_| StoreError::InvalidStoredData)?;
            let payload: Value = serde_json::from_str(&payload)?;
            scan.scanned_through = sequence;
            if kind == "message.user" {
                scan.pass_starts = scan.pass_starts.saturating_add(1);
                continue;
            }
            scan.usage.push(CommittedUsage {
                sequence,
                model_id: payload
                    .get("modelId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input_tokens: payload
                    .get("inputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: payload
                    .get("outputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            });
        }
        Ok(scan)
    }

    /// Accrues one scanned window and advances the cursor in one transaction.
    ///
    /// Refused without writing when the stored cursor is no longer the one the
    /// scan started from: another call already accounted this window, and
    /// counting it twice is worse than skipping a tick. When the local day has
    /// changed, the previous day's warning marker and unpriced flag are cleared
    /// first, so both belong to exactly one day.
    pub fn accrue_scanned_usage(
        &self,
        request: &UsageAccrualRequest,
    ) -> Result<Option<UsageAccrual>, StoreError> {
        validate_identifier("chat_id", &request.chat_id)?;
        validate_identifier("branch_id", &request.branch_id)?;
        validate_local_day(&request.local_day)?;
        validate_epoch_ms("at_epoch_ms", request.at_epoch_ms)?;
        if request.model_micros < 0 || request.tool_micros < 0 {
            return Err(invalid_value(
                "usage",
                "model and tool micro-dollars must be non-negative",
            ));
        }
        if request.scanned_through < request.expected_cursor_sequence {
            return Err(invalid_value(
                "scanned_through",
                "must not move the accounting cursor backwards",
            ));
        }
        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = load_in_transaction(&transaction, &request.chat_id, &request.branch_id)?
            .ok_or_else(|| StoreError::ResidentNotFound {
                chat_id: request.chat_id.clone(),
                branch_id: request.branch_id.clone(),
            })?;
        if record.usage_cursor_sequence != request.expected_cursor_sequence {
            transaction.commit()?;
            return Ok(None);
        }
        let latest_day: Option<String> = transaction
            .query_row(
                "SELECT MAX(local_day) FROM resident_usage
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![request.chat_id, request.branch_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let day_reset = latest_day.as_deref() != Some(request.local_day.as_str());
        if day_reset {
            transaction.execute(
                "UPDATE residents
                 SET unpriced_usage = 0, budget_warning_day = NULL
                 WHERE chat_id = ?1 AND branch_id = ?2",
                params![request.chat_id, request.branch_id],
            )?;
        }
        let unpriced = if request.unpriced || (record.unpriced_usage && !day_reset) {
            1
        } else {
            0
        };
        transaction.execute(
            "INSERT INTO resident_usage(
                 chat_id, branch_id, local_day, model_micros, tool_micros, passes
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(chat_id, branch_id, local_day) DO UPDATE SET
                 model_micros = resident_usage.model_micros + excluded.model_micros,
                 tool_micros = resident_usage.tool_micros + excluded.tool_micros,
                 passes = resident_usage.passes + excluded.passes",
            params![
                request.chat_id,
                request.branch_id,
                request.local_day,
                request.model_micros,
                request.tool_micros,
                i64::from(request.passes),
            ],
        )?;
        let cursor =
            i64::try_from(request.scanned_through).map_err(|_| StoreError::InvalidStoredData)?;
        transaction.execute(
            "UPDATE residents
             SET usage_cursor_sequence = ?3, unpriced_usage = ?4, updated_at_epoch_ms = ?5
             WHERE chat_id = ?1 AND branch_id = ?2",
            params![
                request.chat_id,
                request.branch_id,
                cursor,
                unpriced,
                request.at_epoch_ms,
            ],
        )?;
        let usage = load_usage_in_transaction(
            &transaction,
            &request.chat_id,
            &request.branch_id,
            &request.local_day,
        )?
        .ok_or(StoreError::InvalidStoredData)?;
        transaction.commit()?;
        Ok(Some(UsageAccrual {
            usage,
            cursor_sequence: request.scanned_through,
            day_reset,
        }))
    }

    /// Records that today's 80% warning was appended, once per local day.
    ///
    /// Returns true for the call that claimed the day, so the caller appends
    /// exactly one warning. A second call on the same day writes nothing.
    pub fn claim_budget_warning(
        &self,
        chat_id: &str,
        branch_id: &str,
        local_day: &str,
        at_epoch_ms: i64,
    ) -> Result<bool, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        validate_local_day(local_day)?;
        validate_epoch_ms("at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE residents
             SET budget_warning_day = ?3, updated_at_epoch_ms = ?4
             WHERE chat_id = ?1 AND branch_id = ?2
               AND (budget_warning_day IS NULL OR budget_warning_day <> ?3)",
            params![chat_id, branch_id, local_day, at_epoch_ms],
        )?;
        Ok(changed > 0)
    }
}

/// Reads one usage row inside a transaction.
fn load_usage_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    chat_id: &str,
    branch_id: &str,
    local_day: &str,
) -> Result<Option<ResidentUsage>, StoreError> {
    let row = transaction
        .query_row(
            "SELECT chat_id, branch_id, local_day, model_micros, tool_micros, passes
             FROM resident_usage
             WHERE chat_id = ?1 AND branch_id = ?2 AND local_day = ?3",
            params![chat_id, branch_id, local_day],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(chat_id, branch_id, local_day, model_micros, tool_micros, passes)| {
            Ok(ResidentUsage {
                chat_id,
                branch_id,
                local_day,
                model_micros,
                tool_micros,
                passes: u32::try_from(passes).map_err(|_| StoreError::InvalidStoredData)?,
            })
        },
    )
    .transpose()
}

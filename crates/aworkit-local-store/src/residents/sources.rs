//! Instance-level trigger sources attached to one Resident.
//!
//! Sources are properties of the Resident instance, never of a workflow
//! document. The store persists their configuration, enabled flag, and interval
//! cursor; starting or stopping a watcher or HTTP listener is a supervisor task
//! and deliberately absent here.

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::{
    ResidentStore,
    model::{
        ResidentSource, ResidentSourceKind, invalid_value, validate_config, validate_epoch_ms,
        validate_identifier, validate_optional_epoch_ms, validate_prompt,
    },
};
use crate::StoreError;

const SOURCE_COLUMNS: &str = "source_id, chat_id, branch_id, kind, enabled, config, prompt, \
     next_due_at_epoch_ms, last_fired_at_epoch_ms, created_at_epoch_ms";

struct SourceRow {
    source_id: String,
    chat_id: String,
    branch_id: String,
    kind: String,
    enabled: i64,
    config: String,
    prompt: Option<String>,
    next_due_at_epoch_ms: Option<i64>,
    last_fired_at_epoch_ms: Option<i64>,
    created_at_epoch_ms: i64,
}

impl SourceRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            source_id: row.get(0)?,
            chat_id: row.get(1)?,
            branch_id: row.get(2)?,
            kind: row.get(3)?,
            enabled: row.get(4)?,
            config: row.get(5)?,
            prompt: row.get(6)?,
            next_due_at_epoch_ms: row.get(7)?,
            last_fired_at_epoch_ms: row.get(8)?,
            created_at_epoch_ms: row.get(9)?,
        })
    }

    fn into_source(self) -> Result<ResidentSource, StoreError> {
        Ok(ResidentSource {
            source_id: self.source_id,
            chat_id: self.chat_id,
            branch_id: self.branch_id,
            kind: ResidentSourceKind::parse(&self.kind)?,
            enabled: self.enabled != 0,
            config: serde_json::from_str(&self.config)?,
            prompt: self.prompt,
            next_due_at_epoch_ms: self.next_due_at_epoch_ms,
            last_fired_at_epoch_ms: self.last_fired_at_epoch_ms,
            created_at_epoch_ms: self.created_at_epoch_ms,
        })
    }
}

impl ResidentStore {
    /// Inserts or replaces one source configuration.
    ///
    /// A source id may not be silently moved to another Resident; owner
    /// mismatch is a structural error. The creation timestamp is preserved on
    /// update so listing order remains stable.
    pub fn upsert_source(&self, source: &ResidentSource) -> Result<ResidentSource, StoreError> {
        validate_identifier("source_id", &source.source_id)?;
        validate_identifier("chat_id", &source.chat_id)?;
        validate_identifier("branch_id", &source.branch_id)?;
        validate_config(source.kind, &source.config)?;
        if let Some(prompt) = &source.prompt {
            validate_prompt(prompt)?;
        }
        validate_epoch_ms("created_at_epoch_ms", source.created_at_epoch_ms)?;
        validate_optional_epoch_ms("next_due_at_epoch_ms", source.next_due_at_epoch_ms)?;
        validate_optional_epoch_ms("last_fired_at_epoch_ms", source.last_fired_at_epoch_ms)?;
        let config = serde_json::to_string(&source.config)?;

        let _lease = self.gate.shared()?;
        let mut connection = self.lock_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let resident =
            super::resident::load_in_transaction(&transaction, &source.chat_id, &source.branch_id)?
                .ok_or_else(|| StoreError::ResidentNotFound {
                    chat_id: source.chat_id.clone(),
                    branch_id: source.branch_id.clone(),
                })?;
        if resident.state == super::model::ResidentState::Superseded {
            return Err(StoreError::ResidentAlreadySuperseded {
                chat_id: resident.chat_id,
            });
        }
        if let Some(existing) = load_source_in_transaction(&transaction, &source.source_id)? {
            if existing.chat_id != source.chat_id || existing.branch_id != source.branch_id {
                return Err(invalid_value(
                    "source_id",
                    "already belongs to another Resident",
                ));
            }
        }
        transaction.execute(
            "INSERT INTO resident_sources(
                 source_id, chat_id, branch_id, kind, enabled, config, prompt,
                 next_due_at_epoch_ms, last_fired_at_epoch_ms, created_at_epoch_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(source_id) DO UPDATE SET
                 kind = excluded.kind,
                 enabled = excluded.enabled,
                 config = excluded.config,
                 prompt = excluded.prompt,
                 next_due_at_epoch_ms = excluded.next_due_at_epoch_ms,
                 last_fired_at_epoch_ms = excluded.last_fired_at_epoch_ms",
            params![
                source.source_id,
                source.chat_id,
                source.branch_id,
                source.kind.as_str(),
                i64::from(source.enabled),
                config,
                source.prompt,
                source.next_due_at_epoch_ms,
                source.last_fired_at_epoch_ms,
                source.created_at_epoch_ms,
            ],
        )?;
        let stored = load_source_in_transaction(&transaction, &source.source_id)?;
        transaction.commit()?;
        stored.ok_or(StoreError::ResidentSourceNotFound {
            source_id: source.source_id.clone(),
        })
    }

    /// Deletes one source. Returns false when it did not exist.
    pub fn delete_source(&self, source_id: &str) -> Result<bool, StoreError> {
        validate_identifier("source_id", source_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        Ok(connection.execute(
            "DELETE FROM resident_sources WHERE source_id = ?1",
            params![source_id],
        )? > 0)
    }

    /// Lists a Resident's sources in stable creation order.
    pub fn list_sources(
        &self,
        chat_id: &str,
        branch_id: &str,
    ) -> Result<Vec<ResidentSource>, StoreError> {
        validate_identifier("chat_id", chat_id)?;
        validate_identifier("branch_id", branch_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {SOURCE_COLUMNS} FROM resident_sources
             WHERE chat_id = ?1 AND branch_id = ?2
             ORDER BY created_at_epoch_ms, rowid"
        ))?;
        let rows = statement
            .query_map(params![chat_id, branch_id], SourceRow::read)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(SourceRow::into_source).collect()
    }

    /// Moves an interval source's cursor. Arming never admits a prompt.
    pub fn arm_interval(
        &self,
        source_id: &str,
        next_due_at_epoch_ms: i64,
    ) -> Result<(), StoreError> {
        validate_identifier("source_id", source_id)?;
        validate_epoch_ms("next_due_at_epoch_ms", next_due_at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE resident_sources SET next_due_at_epoch_ms = ?2
             WHERE source_id = ?1 AND kind = 'interval'",
            params![source_id, next_due_at_epoch_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::ResidentSourceNotFound {
                source_id: source_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Records that a source admitted a prompt at the supplied time.
    pub fn mark_source_fired(&self, source_id: &str, at_epoch_ms: i64) -> Result<(), StoreError> {
        validate_identifier("source_id", source_id)?;
        validate_epoch_ms("last_fired_at_epoch_ms", at_epoch_ms)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE resident_sources SET last_fired_at_epoch_ms = ?2 WHERE source_id = ?1",
            params![source_id, at_epoch_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::ResidentSourceNotFound {
                source_id: source_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Enables or disables one source without touching its cursor.
    pub fn set_source_enabled(&self, source_id: &str, enabled: bool) -> Result<(), StoreError> {
        validate_identifier("source_id", source_id)?;
        let _lease = self.gate.shared()?;
        let connection = self.lock_connection()?;
        let changed = connection.execute(
            "UPDATE resident_sources SET enabled = ?2 WHERE source_id = ?1",
            params![source_id, i64::from(enabled)],
        )?;
        if changed == 0 {
            return Err(StoreError::ResidentSourceNotFound {
                source_id: source_id.to_owned(),
            });
        }
        Ok(())
    }
}

/// Reads every source of one Resident inside a transaction.
///
/// Restart copies these rows and returns the copies without a second read
/// outside the transaction, so the planning read and the write see the same
/// source set.
pub(super) fn sources_in_transaction(
    transaction: &Transaction<'_>,
    chat_id: &str,
    branch_id: &str,
) -> Result<Vec<ResidentSource>, StoreError> {
    let mut statement = transaction.prepare(&format!(
        "SELECT {SOURCE_COLUMNS} FROM resident_sources
         WHERE chat_id = ?1 AND branch_id = ?2
         ORDER BY created_at_epoch_ms, rowid"
    ))?;
    let rows = statement
        .query_map(params![chat_id, branch_id], SourceRow::read)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(SourceRow::into_source).collect()
}

/// Reads one source inside a transaction.
fn load_source_in_transaction(
    transaction: &Transaction<'_>,
    source_id: &str,
) -> Result<Option<ResidentSource>, StoreError> {
    let row = transaction
        .query_row(
            &format!("SELECT {SOURCE_COLUMNS} FROM resident_sources WHERE source_id = ?1"),
            params![source_id],
            SourceRow::read,
        )
        .optional()?;
    row.map(SourceRow::into_source).transpose()
}

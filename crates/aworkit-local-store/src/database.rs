//! Versioned SQLite schema shared by semantic history and artifact metadata.

use std::{fs, path::Path};

use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;

pub(crate) const HISTORY_SCHEMA_VERSION: i32 = 7;

pub(crate) fn open_history_database(path: &Path) -> Result<Connection, StoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let connection = Connection::open(path)?;
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA busy_timeout = 5000;",
    )?;
    ensure_history_schema(&connection)?;
    Ok(connection)
}

pub(crate) fn ensure_history_schema(connection: &Connection) -> Result<(), StoreError> {
    let found: i32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > HISTORY_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedStorageVersion {
            found: u32::try_from(found).unwrap_or(u32::MAX),
            supported: u32::try_from(HISTORY_SCHEMA_VERSION).expect("positive schema version"),
        });
    }
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS chat_streams (
             chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, run_id TEXT NOT NULL DEFAULT '',
             head_sequence INTEGER NOT NULL, aggregate_version INTEGER NOT NULL DEFAULT 0,
             mode TEXT NOT NULL DEFAULT 'chat',
             PRIMARY KEY (chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS semantic_events (
             event_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             sequence INTEGER NOT NULL, schema_version INTEGER NOT NULL DEFAULT 1,
             kind TEXT NOT NULL, payload TEXT NOT NULL,
             UNIQUE (chat_id, branch_id, sequence),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS attempts (
             attempt_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             operation_id TEXT NOT NULL, ordinal INTEGER NOT NULL, outcome_class TEXT NOT NULL,
             UNIQUE (chat_id, branch_id, operation_id, ordinal),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS checkpoints (
             chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, committed_sequence INTEGER NOT NULL,
             reducer_version TEXT NOT NULL, state_hash TEXT NOT NULL, frozen_snapshot_ref TEXT,
             PRIMARY KEY (chat_id, branch_id, committed_sequence),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS deduplication (
             key_type TEXT NOT NULL, key TEXT NOT NULL, request_hash TEXT NOT NULL,
             chat_id TEXT NOT NULL DEFAULT '', branch_id TEXT NOT NULL DEFAULT '',
             receipt TEXT NOT NULL, PRIMARY KEY (key_type, key)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS delivery_outbox (
             outbox_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             commit_sequence INTEGER NOT NULL, delivery_cursor INTEGER NOT NULL DEFAULT 0,
             destination TEXT NOT NULL, schema_version INTEGER NOT NULL DEFAULT 1,
             payload TEXT NOT NULL, payload_hash TEXT NOT NULL DEFAULT '',
             delivered INTEGER NOT NULL DEFAULT 0 CHECK(delivered IN (0, 1)),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS prepared_artifacts (
             token_id TEXT PRIMARY KEY, artifact_id TEXT NOT NULL, content_hash TEXT NOT NULL,
             byte_size INTEGER NOT NULL, media_type TEXT NOT NULL, logical_name TEXT NOT NULL,
             staging_generation INTEGER NOT NULL DEFAULT 1,
             prepared_at_epoch_ms INTEGER NOT NULL DEFAULT 0, finalized_event_id TEXT
         ) STRICT;
         CREATE TABLE IF NOT EXISTS artifacts (
             artifact_id TEXT PRIMARY KEY, content_hash TEXT NOT NULL, byte_size INTEGER NOT NULL,
             media_type TEXT NOT NULL, logical_name TEXT NOT NULL,
             created_generation INTEGER NOT NULL DEFAULT 1,
             created_at_epoch_ms INTEGER NOT NULL DEFAULT 0,
             retention_class TEXT NOT NULL DEFAULT 'chat',
             availability TEXT NOT NULL DEFAULT 'available'
         ) STRICT;
         CREATE TABLE IF NOT EXISTS artifact_references (
             artifact_id TEXT NOT NULL, origin_event_id TEXT NOT NULL,
             PRIMARY KEY (artifact_id, origin_event_id),
             FOREIGN KEY (artifact_id) REFERENCES artifacts(artifact_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS store_state (
             key TEXT PRIMARY KEY, value TEXT NOT NULL
         ) STRICT;
         -- Residents are Chats that are woken by trigger sources instead of
         -- only by the composer. Operational queue rows and resident state
         -- live here; the canonical conversation stays in semantic_events.
         CREATE TABLE IF NOT EXISTS residents (
             chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             title TEXT NOT NULL, workflow_id TEXT NOT NULL, project_id TEXT,
             state TEXT NOT NULL, pause_reason TEXT, pause_detail TEXT,
             provider_failure_streak INTEGER NOT NULL DEFAULT 0,
             daily_budget_micros INTEGER, provider_retry_limit INTEGER NOT NULL DEFAULT 10,
             created_at_epoch_ms INTEGER NOT NULL, updated_at_epoch_ms INTEGER NOT NULL,
             last_pass_started_at_epoch_ms INTEGER, last_pass_finished_at_epoch_ms INTEGER,
             last_pass_outcome TEXT,
             usage_cursor_sequence INTEGER NOT NULL DEFAULT 0,
             budget_warning_day TEXT,
             unpriced_usage INTEGER NOT NULL DEFAULT 0,
             prompt TEXT,
             PRIMARY KEY (chat_id, branch_id),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS resident_sources (
             source_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             kind TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
             config TEXT NOT NULL DEFAULT '{}', prompt TEXT,
             next_due_at_epoch_ms INTEGER, last_fired_at_epoch_ms INTEGER,
             created_at_epoch_ms INTEGER NOT NULL,
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS resident_queue (
             item_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
             source_id TEXT, origin TEXT NOT NULL, group_key TEXT,
             prompt TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '{}',
             status TEXT NOT NULL, superseded_by TEXT, prompt_id TEXT, idempotency_key TEXT,
             callback_url TEXT, created_at_epoch_ms INTEGER NOT NULL,
             started_at_epoch_ms INTEGER, finished_at_epoch_ms INTEGER,
             result_text TEXT, result_sequence_start INTEGER, result_sequence_end INTEGER,
             error TEXT,
             UNIQUE (chat_id, prompt_id), UNIQUE (chat_id, idempotency_key),
             FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS resident_usage (
             chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, local_day TEXT NOT NULL,
             model_micros INTEGER NOT NULL DEFAULT 0, tool_micros INTEGER NOT NULL DEFAULT 0,
             passes INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (chat_id, branch_id, local_day)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS resident_queue_pending
             ON resident_queue(chat_id, status, created_at_epoch_ms);
         CREATE INDEX IF NOT EXISTS resident_queue_group
             ON resident_queue(chat_id, branch_id, group_key, status)
             WHERE group_key IS NOT NULL;
         CREATE INDEX IF NOT EXISTS resident_sources_owner
             ON resident_sources(chat_id, branch_id);
         -- One-way Resident Telegram deliveries. A delivery row is drained by
         -- the poller after the Resident row may already be gone, so it names
         -- its bot by key and carries no foreign key: a deleted Resident leaves
         -- its rows to be drained or pruned explicitly.
         CREATE TABLE IF NOT EXISTS telegram_delivery (
             delivery_id TEXT PRIMARY KEY,
             bot_key TEXT NOT NULL,
             chat_id TEXT NOT NULL,
             text TEXT NOT NULL,
             attempts INTEGER NOT NULL DEFAULT 0,
             next_attempt_at_epoch_ms INTEGER NOT NULL,
             created_at_epoch_ms INTEGER NOT NULL,
             state TEXT NOT NULL,
             last_error TEXT
         ) STRICT;
         CREATE INDEX IF NOT EXISTS telegram_delivery_due
             ON telegram_delivery(state, next_attempt_at_epoch_ms);
         -- Long-poll cursor per bot key. The offset is the next Telegram update
         -- id to acknowledge; a crash before the state write replays updates.
         CREATE TABLE IF NOT EXISTS telegram_poll_state (
             bot_key TEXT PRIMARY KEY,
             next_offset INTEGER NOT NULL DEFAULT 0,
             last_error TEXT,
             updated_at_epoch_ms INTEGER NOT NULL
         ) STRICT;",
    )?;

    migrate_legacy_artifact_tables(connection)?;

    add_column_if_missing(
        connection,
        "chat_streams",
        "run_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    add_column_if_missing(
        connection,
        "chat_streams",
        "mode",
        "TEXT NOT NULL DEFAULT 'chat'",
    )?;
    add_column_if_missing(
        connection,
        "chat_streams",
        "aggregate_version",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        connection,
        "semantic_events",
        "schema_version",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    add_column_if_missing(
        connection,
        "deduplication",
        "chat_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    add_column_if_missing(
        connection,
        "deduplication",
        "branch_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    add_column_if_missing(
        connection,
        "delivery_outbox",
        "delivery_cursor",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        connection,
        "delivery_outbox",
        "schema_version",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    add_column_if_missing(
        connection,
        "delivery_outbox",
        "payload_hash",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    add_column_if_missing(
        connection,
        "prepared_artifacts",
        "prepared_at_epoch_ms",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        connection,
        "artifacts",
        "created_at_epoch_ms",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    // Schema v5 adds the Resident accounting cursor and its per-day flags.
    // The cursor is backfilled to the current head only when the column is
    // first created, so an upgrade never prices the history a Resident already
    // ran into today's ceiling.
    let residents_before_usage_columns = table_columns(connection, "residents")?;
    let usage_cursor_was_missing = !residents_before_usage_columns
        .iter()
        .any(|column| column == "usage_cursor_sequence");
    add_column_if_missing(
        connection,
        "residents",
        "usage_cursor_sequence",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(connection, "residents", "budget_warning_day", "TEXT")?;
    add_column_if_missing(
        connection,
        "residents",
        "unpriced_usage",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    if usage_cursor_was_missing {
        connection.execute_batch(
            "UPDATE residents SET usage_cursor_sequence = COALESCE((
                 SELECT chat_streams.head_sequence FROM chat_streams
                 WHERE chat_streams.chat_id = residents.chat_id
                   AND chat_streams.branch_id = residents.branch_id
             ), 0);",
        )?;
    }
    // Schema v6 adds the Resident's standing prompt. Existing rows keep NULL,
    // which means "no standing prompt": every trigger keeps its own template or
    // the deterministic default it used before the column existed.
    add_column_if_missing(connection, "residents", "prompt", "TEXT")?;
    // Schema v7 adds the per-Run Telegram binding. Every column starts NULL (or
    // 0 for `enabled`), which means "no bot bound": an upgraded Resident keeps
    // behaving exactly as before until the user pairs a bot.
    add_column_if_missing(connection, "residents", "telegram_credential_ref", "TEXT")?;
    add_column_if_missing(connection, "residents", "telegram_bot_username", "TEXT")?;
    add_column_if_missing(connection, "residents", "telegram_chat_id", "TEXT")?;
    add_column_if_missing(connection, "residents", "telegram_paired_user_id", "TEXT")?;
    add_column_if_missing(
        connection,
        "residents",
        "telegram_enabled",
        "INTEGER NOT NULL DEFAULT 0",
    )?;

    connection.execute_batch(
        "UPDATE chat_streams SET run_id = chat_id WHERE run_id = '';
         UPDATE chat_streams SET aggregate_version = head_sequence WHERE aggregate_version = 0;
         UPDATE delivery_outbox SET delivery_cursor = rowid WHERE delivery_cursor = 0;
         CREATE UNIQUE INDEX IF NOT EXISTS delivery_outbox_cursor
             ON delivery_outbox(delivery_cursor);
         CREATE INDEX IF NOT EXISTS delivery_outbox_pending
             ON delivery_outbox(delivered, delivery_cursor);
         CREATE INDEX IF NOT EXISTS semantic_events_stream
             ON semantic_events(chat_id, branch_id, sequence);
         CREATE INDEX IF NOT EXISTS semantic_events_kind
             ON semantic_events(chat_id, branch_id, kind, sequence);
         CREATE INDEX IF NOT EXISTS semantic_events_span_lookup
             ON semantic_events(chat_id, branch_id, json_extract(payload, '$.spanId'), sequence)
             WHERE kind GLOB 'span.*';
         -- Delegated child evidence is read as one child-scoped page. The
         -- expression index makes that read a bounded range scan instead of a
         -- scan of unrelated parent history.
         CREATE INDEX IF NOT EXISTS semantic_events_subagent_child
             ON semantic_events(chat_id, branch_id, json_extract(payload, '$.subagentChildId'), sequence)
             WHERE json_extract(payload, '$.subagentChildId') IS NOT NULL;
         CREATE INDEX IF NOT EXISTS prepared_artifacts_age
             ON prepared_artifacts(finalized_event_id, prepared_at_epoch_ms);
         PRAGMA user_version = 7;",
    )?;
    Ok(())
}

fn add_column_if_missing(
    connection: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<(), StoreError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == column) {
        connection.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
        ))?;
    }
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<String>, StoreError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    Ok(statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?)
}

fn migrate_legacy_artifact_tables(connection: &Connection) -> Result<(), StoreError> {
    let artifact_columns = table_columns(connection, "artifacts")?;
    if artifact_columns
        .iter()
        .any(|column| column == "origin_event_id")
    {
        connection.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE IF EXISTS artifact_references;
             ALTER TABLE artifacts RENAME TO artifacts_legacy;
             CREATE TABLE artifacts (
               artifact_id TEXT PRIMARY KEY, content_hash TEXT NOT NULL, byte_size INTEGER NOT NULL,
               media_type TEXT NOT NULL, logical_name TEXT NOT NULL,
               created_generation INTEGER NOT NULL DEFAULT 1,
               retention_class TEXT NOT NULL DEFAULT 'chat',
               availability TEXT NOT NULL DEFAULT 'available'
             ) STRICT;
             INSERT INTO artifacts(artifact_id, content_hash, byte_size, media_type, logical_name)
               SELECT artifact_id, content_hash, byte_size, media_type, logical_name
               FROM artifacts_legacy;
             CREATE TABLE artifact_references (
               artifact_id TEXT NOT NULL, origin_event_id TEXT NOT NULL,
               PRIMARY KEY (artifact_id, origin_event_id),
               FOREIGN KEY (artifact_id) REFERENCES artifacts(artifact_id)
             ) STRICT;
             INSERT OR IGNORE INTO artifact_references(artifact_id, origin_event_id)
               SELECT artifact_id, origin_event_id FROM artifacts_legacy
               WHERE origin_event_id IS NOT NULL;
             DROP TABLE artifacts_legacy;
             PRAGMA foreign_keys = ON;",
        )?;
    }

    let prepared_columns = table_columns(connection, "prepared_artifacts")?;
    if !prepared_columns
        .iter()
        .any(|column| column == "staging_generation")
    {
        connection.execute_batch(
            "ALTER TABLE prepared_artifacts RENAME TO prepared_artifacts_legacy;
             CREATE TABLE prepared_artifacts (
               token_id TEXT PRIMARY KEY, artifact_id TEXT NOT NULL, content_hash TEXT NOT NULL,
               byte_size INTEGER NOT NULL, media_type TEXT NOT NULL, logical_name TEXT NOT NULL,
               staging_generation INTEGER NOT NULL DEFAULT 1, finalized_event_id TEXT
             ) STRICT;
             INSERT INTO prepared_artifacts(
               token_id, artifact_id, content_hash, byte_size, media_type, logical_name,
               finalized_event_id
             ) SELECT token_id, artifact_id, content_hash, byte_size, media_type, logical_name,
                      finalized_event_id
                 FROM prepared_artifacts_legacy;
             DROP TABLE prepared_artifacts_legacy;",
        )?;
    }
    Ok(())
}

pub(crate) fn sqlite_integrity(connection: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    Ok(statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn schema_version(connection: &Connection) -> Result<i32, StoreError> {
    Ok(connection.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

pub(crate) fn quarantine_reason(connection: &Connection) -> Result<Option<String>, StoreError> {
    Ok(connection
        .query_row(
            "SELECT value FROM store_state WHERE key = 'quarantine_reason'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn quarantine(connection: &Connection, reason: &str) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO store_state(key, value) VALUES ('quarantine_reason', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [reason],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn path(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("aworkit-{label}-{nonce}.sqlite"))
    }

    #[test]
    fn migrates_legacy_history_columns_without_losing_semantic_rows() {
        let path = path("legacy-history");
        let legacy = Connection::open(&path).expect("legacy");
        legacy
            .execute_batch(
                "CREATE TABLE chat_streams (
                   chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
                   head_sequence INTEGER NOT NULL,
                   PRIMARY KEY(chat_id, branch_id)
                 ) STRICT;
                 CREATE TABLE semantic_events (
                   event_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
                   sequence INTEGER NOT NULL, kind TEXT NOT NULL, payload TEXT NOT NULL,
                   UNIQUE(chat_id, branch_id, sequence)
                 ) STRICT;
                 INSERT INTO chat_streams VALUES ('chat_01', 'main', 1);
                 INSERT INTO semantic_events VALUES (
                   'event_01', 'chat_01', 'main', 1, 'input.accepted',
                   '{\"schemaVersion\":1}'
                 );
                 PRAGMA user_version = 1;",
            )
            .expect("legacy schema");
        drop(legacy);

        let migrated = open_history_database(&path).expect("migration");
        let stream: (String, i64, i64) = migrated
            .query_row(
                "SELECT run_id, head_sequence, aggregate_version FROM chat_streams",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("stream");
        assert_eq!(stream, ("chat_01".into(), 1, 1));
        let event: (String, i64) = migrated
            .query_row(
                "SELECT event_id, schema_version FROM semantic_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("event");
        assert_eq!(event, ("event_01".into(), 1));
        assert_eq!(
            schema_version(&migrated).expect("version"),
            HISTORY_SCHEMA_VERSION
        );
        drop(migrated);
        fs::remove_file(path).expect("cleanup");
    }

    #[test]
    fn upgrades_a_v3_database_in_place_and_keeps_chat_mode() {
        let path = path("v3-residents");
        let v3 = Connection::open(&path).expect("v3");
        v3.execute_batch(
            "CREATE TABLE chat_streams (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, run_id TEXT NOT NULL DEFAULT '',
               head_sequence INTEGER NOT NULL, aggregate_version INTEGER NOT NULL DEFAULT 0,
               PRIMARY KEY(chat_id, branch_id)
             ) STRICT;
             INSERT INTO chat_streams(chat_id, branch_id, run_id, head_sequence, aggregate_version)
               VALUES ('chat_v3', 'main', 'chat_v3', 7, 7);
             PRAGMA user_version = 3;",
        )
        .expect("v3 schema");
        drop(v3);

        let upgraded = open_history_database(&path).expect("upgrade");
        assert_eq!(
            schema_version(&upgraded).expect("version"),
            HISTORY_SCHEMA_VERSION
        );
        let mode: String = upgraded
            .query_row(
                "SELECT mode FROM chat_streams WHERE chat_id = 'chat_v3'",
                [],
                |row| row.get(0),
            )
            .expect("existing stream keeps its mode default");
        assert_eq!(mode, "chat");
        for table in [
            "residents",
            "resident_sources",
            "resident_queue",
            "resident_usage",
        ] {
            let found: i64 = upgraded
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert_eq!(found, 1, "resident table {table} was not created");
        }
        drop(upgraded);

        let reopened = open_history_database(&path).expect("idempotent reopen");
        assert_eq!(
            schema_version(&reopened).expect("version"),
            HISTORY_SCHEMA_VERSION
        );
        drop(reopened);
        fs::remove_file(path).expect("cleanup");
    }

    #[test]
    fn upgrades_a_v4_database_and_backfills_the_usage_cursor_to_the_head() {
        let path = path("v4-usage-cursor");
        let v4 = Connection::open(&path).expect("v4");
        v4.execute_batch(
            "CREATE TABLE chat_streams (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, run_id TEXT NOT NULL DEFAULT '',
               head_sequence INTEGER NOT NULL, aggregate_version INTEGER NOT NULL DEFAULT 0,
               mode TEXT NOT NULL DEFAULT 'chat',
               PRIMARY KEY(chat_id, branch_id)
             ) STRICT;
             CREATE TABLE residents (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
               title TEXT NOT NULL, workflow_id TEXT NOT NULL, project_id TEXT,
               state TEXT NOT NULL, pause_reason TEXT, pause_detail TEXT,
               provider_failure_streak INTEGER NOT NULL DEFAULT 0,
               daily_budget_micros INTEGER, provider_retry_limit INTEGER NOT NULL DEFAULT 10,
               created_at_epoch_ms INTEGER NOT NULL, updated_at_epoch_ms INTEGER NOT NULL,
               last_pass_started_at_epoch_ms INTEGER, last_pass_finished_at_epoch_ms INTEGER,
               last_pass_outcome TEXT,
               PRIMARY KEY (chat_id, branch_id)
             ) STRICT;
             INSERT INTO chat_streams(chat_id, branch_id, run_id, head_sequence, mode)
               VALUES ('chat_v4', 'main', 'chat_v4', 9, 'resident');
             INSERT INTO residents(
               chat_id, branch_id, title, workflow_id, state,
               created_at_epoch_ms, updated_at_epoch_ms, daily_budget_micros
             ) VALUES ('chat_v4', 'main', 'Resident', 'wf', 'idle', 1, 1, 2500000);
             PRAGMA user_version = 4;",
        )
        .expect("v4 schema");
        drop(v4);

        let upgraded = open_history_database(&path).expect("upgrade");
        assert_eq!(
            schema_version(&upgraded).expect("version"),
            HISTORY_SCHEMA_VERSION
        );
        let (cursor, warning, unpriced): (i64, Option<String>, i64) = upgraded
            .query_row(
                "SELECT usage_cursor_sequence, budget_warning_day, unpriced_usage
                 FROM residents WHERE chat_id = 'chat_v4'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("resident row");
        assert_eq!(
            (cursor, warning, unpriced),
            (9, None, 0),
            "an upgrade skips the history already committed and starts clean"
        );
        drop(upgraded);

        let reopened = open_history_database(&path).expect("idempotent reopen");
        let cursor: i64 = reopened
            .query_row(
                "SELECT usage_cursor_sequence FROM residents WHERE chat_id = 'chat_v4'",
                [],
                |row| row.get(0),
            )
            .expect("resident row after reopen");
        assert_eq!(cursor, 9, "a reopen never re-runs the backfill");
        drop(reopened);
        fs::remove_file(path).expect("cleanup");
    }

    #[test]
    fn refuses_newer_history_schema_without_downgrading_it() {
        let path = path("future-history");
        let future = Connection::open(&path).expect("future");
        future
            .execute_batch("PRAGMA user_version = 99;")
            .expect("future version");
        drop(future);
        assert!(matches!(
            open_history_database(&path),
            Err(StoreError::UnsupportedStorageVersion {
                found: 99,
                supported: 7
            })
        ));
        let unchanged = Connection::open(&path).expect("unchanged");
        assert_eq!(schema_version(&unchanged).expect("version"), 99);
        drop(unchanged);
        fs::remove_file(path).expect("cleanup");
    }
}

//! Durable foundation for Resident Runs: settings, instance trigger sources,
//! the admission queue, pass bookkeeping, and daily usage.
//!
//! A Resident is one ordinary Chat stream with `chat_streams.mode = 'resident'`.
//! This module owns only the operational rows around that stream. It never
//! writes canonical semantic events: accepted triggers, pass boundaries, and
//! state changes are appended by the command surface through the normal ledger
//! commit path.
//!
//! Every mutation runs in one immediate transaction on the store connection.
//! Timestamps are always supplied by the caller so tests and replays are
//! deterministic; [`now_epoch_ms`] is the small call-site helper.

mod model;
mod queue;
mod resident;
mod schedule;
mod sources;
mod usage;

#[cfg(test)]
mod tests;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;

use crate::{StoreError, database::open_history_database, maintenance::MaintenanceGate};

pub use model::{
    AdmitError, AdmitOutcome, CommittedUsage, CreateResidentRequest, InterruptedRecovery,
    MAX_TELEGRAM_ATTEMPTS, MAX_TELEGRAM_TEXT_BYTES, NewQueueItem, NewTelegramDelivery, PauseReason,
    QueueItem, QueueOrigin, QueueSnapshot, QueueStatus, ResidentRecord, ResidentSource,
    ResidentSourceIdMapping, ResidentSourceKind, ResidentState, ResidentTelegramSettings,
    ResidentUsage, RestartOutcome, RestartResidentRequest, TelegramDeliveryRow,
    TelegramDeliveryState, UsageAccrual, UsageAccrualRequest, UsageScan,
};
pub use schedule::{
    IntervalSchedule, InvalidSchedule, MAX_JITTER_SECONDS, ScheduleUnit, interval_schedule,
    jitter_seconds, normalize_interval_config,
};

/// Handle to the Resident tables in the local history database.
///
/// Clones share one connection and mutex, so every Resident transition is
/// serialized exactly like the canonical ledger writer. The desktop runtime
/// obtains a handle with `LocalHistoryStore::resident_store`; a standalone
/// handle can also be opened directly for focused storage tests.
#[derive(Clone)]
pub struct ResidentStore {
    path: Arc<PathBuf>,
    gate: MaintenanceGate,
    connection: Arc<Mutex<Connection>>,
}

impl ResidentStore {
    /// Opens or creates a history database and ensures the current schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let parent = path.parent().ok_or(StoreError::InvalidStorePath)?;
        fs::create_dir_all(parent)?;
        let parent = dunce::canonicalize(parent)?;
        let file_name = path.file_name().ok_or(StoreError::InvalidStorePath)?;
        let path = parent.join(file_name);
        let gate = MaintenanceGate::for_root(&parent)?;
        let _lease = gate.shared()?;
        let connection = open_history_database(&path)?;
        Ok(Self {
            path: Arc::new(path),
            gate,
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Builds a handle that shares an existing history connection.
    ///
    /// The caller already holds the maintenance gate, so this never reopens the
    /// SQLite file and never acquires a second writer.
    pub(crate) fn from_shared(
        path: Arc<PathBuf>,
        gate: MaintenanceGate,
        connection: Arc<Mutex<Connection>>,
    ) -> Self {
        Self {
            path,
            gate,
            connection,
        }
    }

    /// The history database backing Resident rows.
    #[must_use]
    pub fn database_path(&self) -> &Path {
        self.path.as_ref()
    }

    fn lock_connection(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.connection
            .lock()
            .map_err(|_| StoreError::PoisonedConnection)
    }
}

/// Current wall-clock time in epoch milliseconds for callers of this store.
///
/// The store itself never reads the clock; callers pass the result explicitly so
/// queue ordering and tests stay deterministic.
#[must_use]
pub fn now_epoch_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod telegram_tests {
    use std::path::{Path, PathBuf};

    use rusqlite::Connection;

    use super::{
        CreateResidentRequest, NewTelegramDelivery, ResidentRecord, ResidentState, ResidentStore,
        ResidentTelegramSettings, RestartResidentRequest, TelegramDeliveryState,
    };
    use crate::StoreError;

    const CHAT: &str = "chat_telegram";
    const BRANCH: &str = "main";
    const BASE: i64 = 1_700_000_000_000;
    const BOT_KEY: &str = "resident:chat_telegram/main";

    fn temp_store(label: &str) -> (ResidentStore, PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir()
            .join(format!("aworkit-telegram-{label}-{nonce}"))
            .join("history.sqlite3");
        let store = ResidentStore::open(&path).expect("open resident store");
        (store, path)
    }

    fn cleanup(store: ResidentStore, path: &Path) {
        drop(store);
        std::fs::remove_file(path).expect("cleanup");
    }

    fn create(store: &ResidentStore) -> ResidentRecord {
        store
            .create_resident(&CreateResidentRequest {
                chat_id: CHAT.into(),
                branch_id: BRANCH.into(),
                title: "Nightly triage".into(),
                workflow_id: "workflow_default".into(),
                project_id: None,
                daily_budget_micros: None,
                provider_retry_limit: 10,
                prompt: Some("Triage the overnight queue.".into()),
                created_at_epoch_ms: BASE,
            })
            .expect("create resident")
    }

    fn binding() -> ResidentTelegramSettings {
        ResidentTelegramSettings {
            telegram_credential_ref: Some("credential_telegram_bot".into()),
            telegram_bot_username: Some("triage_bot".into()),
            telegram_chat_id: Some("424242".into()),
            telegram_paired_user_id: Some("4242".into()),
            telegram_enabled: true,
        }
    }

    fn delivery(
        id: &str,
        next_attempt_at_epoch_ms: i64,
        created_at_epoch_ms: i64,
    ) -> NewTelegramDelivery {
        NewTelegramDelivery {
            delivery_id: id.into(),
            bot_key: BOT_KEY.into(),
            chat_id: "424242".into(),
            text: format!("delivery {id}"),
            next_attempt_at_epoch_ms,
            created_at_epoch_ms,
        }
    }

    fn ids(rows: &[super::TelegramDeliveryRow]) -> Vec<&str> {
        rows.iter().map(|row| row.delivery_id.as_str()).collect()
    }

    /// A fresh store must carry the v7 Resident columns, both Telegram tables
    /// and the due index, so a new install and an upgrade agree on the shape.
    #[test]
    fn fresh_open_has_the_v7_telegram_schema() {
        let (store, path) = temp_store("schema");
        let connection = Connection::open(store.database_path()).expect("raw connection");

        let version: i32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, 7);

        let mut statement = connection
            .prepare("PRAGMA table_info(residents)")
            .expect("table info");
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns")
            .collect::<Result<Vec<_>, _>>()
            .expect("read columns");
        for expected in [
            "telegram_credential_ref",
            "telegram_bot_username",
            "telegram_chat_id",
            "telegram_paired_user_id",
            "telegram_enabled",
        ] {
            assert!(
                columns.iter().any(|column| column == expected),
                "residents.{expected} was not added"
            );
        }

        for table in ["telegram_delivery", "telegram_poll_state"] {
            let found: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert_eq!(found, 1, "{table} was not created");
        }
        let index: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'telegram_delivery_due'",
                [],
                |row| row.get(0),
            )
            .expect("index lookup");
        assert_eq!(index, 1, "the due index was not created");

        drop(statement);
        drop(connection);
        cleanup(store, &path);
    }

    /// A new Resident starts unbound; the binding round-trips through the
    /// record, the snapshot readers and a Restart, which keeps it.
    #[test]
    fn telegram_settings_round_trip_and_survive_a_restart() {
        let (store, path) = temp_store("round-trip");
        let created = create(&store);
        assert_eq!(created.telegram_credential_ref, None);
        assert_eq!(created.telegram_bot_username, None);
        assert_eq!(created.telegram_chat_id, None);
        assert_eq!(created.telegram_paired_user_id, None);
        assert!(!created.telegram_enabled);

        let updated = store
            .update_resident_telegram(CHAT, BRANCH, &binding(), BASE + 10)
            .expect("bind the bot");
        assert_eq!(
            updated.telegram_credential_ref.as_deref(),
            Some("credential_telegram_bot")
        );
        assert_eq!(updated.telegram_bot_username.as_deref(), Some("triage_bot"));
        assert_eq!(updated.telegram_chat_id.as_deref(), Some("424242"));
        assert_eq!(updated.telegram_paired_user_id.as_deref(), Some("4242"));
        assert!(updated.telegram_enabled);
        assert_eq!(updated.updated_at_epoch_ms, BASE + 10);

        let loaded = store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident");
        assert_eq!(loaded.telegram_chat_id.as_deref(), Some("424242"));
        let listed = store.list_residents().expect("list");
        assert_eq!(
            listed[0].telegram_bot_username.as_deref(),
            Some("triage_bot")
        );

        let restarted = store
            .restart_resident(&RestartResidentRequest {
                old_chat_id: CHAT.into(),
                old_branch_id: BRANCH.into(),
                new_chat_id: "chat_telegram_next".into(),
                new_branch_id: BRANCH.into(),
                source_ids: Vec::new(),
                local_day: "2026-12-07".into(),
                at_epoch_ms: BASE + 20,
            })
            .expect("restart");
        let next = restarted.resident;
        assert_eq!(
            next.telegram_credential_ref,
            binding().telegram_credential_ref
        );
        assert_eq!(next.telegram_bot_username, binding().telegram_bot_username);
        assert_eq!(next.telegram_chat_id, binding().telegram_chat_id);
        assert_eq!(
            next.telegram_paired_user_id,
            binding().telegram_paired_user_id
        );
        assert!(next.telegram_enabled, "a restart keeps the bot binding");
        assert_eq!(next.prompt.as_deref(), Some("Triage the overnight queue."));
        assert_eq!(next.state, ResidentState::Idle);

        let old = store
            .load_resident(CHAT, BRANCH)
            .expect("load old")
            .expect("old resident");
        assert_eq!(old.state, ResidentState::Superseded);
        assert!(matches!(
            store.update_resident_telegram(CHAT, BRANCH, &binding(), BASE + 30),
            Err(StoreError::ResidentAlreadySuperseded { .. })
        ));

        cleanup(store, &path);
    }

    /// The delivery queue is ordered by due time, a retry moves the row back,
    /// and a settled row leaves the due scan.
    #[test]
    fn delivery_enqueue_due_retry_and_settlement_ordering() {
        let (store, path) = temp_store("delivery");
        store
            .enqueue(&delivery("delivery-a", 2_000, 100))
            .expect("enqueue a");
        store
            .enqueue(&delivery("delivery-b", 1_000, 300))
            .expect("enqueue b");
        store
            .enqueue(&delivery("delivery-c", 3_000, 50))
            .expect("enqueue c");

        let due = store.due(2_500, 10).expect("due");
        assert_eq!(ids(&due), ["delivery-b", "delivery-a"]);
        assert_eq!(due[0].attempts, 0);
        assert_eq!(due[0].state, TelegramDeliveryState::Pending);

        store
            .mark_retry("delivery-a", 1, 5_000, "flood wait")
            .expect("retry a");
        let due = store.due(2_500, 10).expect("due again");
        assert_eq!(ids(&due), ["delivery-b"]);

        let due = store.due(5_000, 10).expect("retry due");
        assert_eq!(ids(&due), ["delivery-b", "delivery-c", "delivery-a"]);
        let retried = due
            .iter()
            .find(|row| row.delivery_id == "delivery-a")
            .expect("retried row");
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.last_error.as_deref(), Some("flood wait"));

        store
            .mark_delivered("delivery-b", 6_001)
            .expect("deliver b");
        let due = store.due(9_000, 10).expect("due after b");
        assert_eq!(ids(&due), ["delivery-c", "delivery-a"]);

        store
            .mark_failed("delivery-a", "bot was blocked")
            .expect("fail a");
        let due = store.due(9_000, 10).expect("due after a");
        assert_eq!(ids(&due), ["delivery-c"]);
        assert_eq!(due[0].state, TelegramDeliveryState::Pending);

        assert_eq!(
            store.prune_delivered(6_002).expect("prune"),
            1,
            "only the delivered row is prunable"
        );
        assert!(store.due(9_000, 0).expect("zero limit").is_empty());
        store
            .mark_delivered("delivery-c", 9_500)
            .expect("deliver c");
        assert!(matches!(
            store.mark_delivered("delivery-missing", 9_500),
            Err(StoreError::ResidentInvalidValue { .. })
        ));

        let oversized = NewTelegramDelivery {
            text: "x".repeat(super::MAX_TELEGRAM_TEXT_BYTES + 1),
            ..delivery("delivery-toolong", 1, 1)
        };
        assert!(matches!(
            store.enqueue(&oversized),
            Err(StoreError::ResidentInvalidValue { .. })
        ));
        let attempts_beyond_bound = store.mark_retry(
            "delivery-c",
            super::MAX_TELEGRAM_ATTEMPTS + 1,
            9_500,
            "still failing",
        );
        assert!(matches!(
            attempts_beyond_bound,
            Err(StoreError::ResidentInvalidValue { .. })
        ));

        cleanup(store, &path);
    }

    /// Poll state is an upsert: the first write creates it, a later write moves
    /// the offset and can clear the recorded error.
    #[test]
    fn telegram_poll_state_upserts_and_clears_the_error() {
        let (store, path) = temp_store("poll-state");
        assert_eq!(
            store.telegram_poll_state(BOT_KEY).expect("missing state"),
            None
        );

        store
            .set_telegram_poll_state(BOT_KEY, 0, None, BASE)
            .expect("first poll");
        assert_eq!(
            store.telegram_poll_state(BOT_KEY).expect("state"),
            Some((0, None))
        );

        store
            .set_telegram_poll_state(BOT_KEY, 42, Some("read timeout"), BASE + 1)
            .expect("advance with an error");
        assert_eq!(
            store.telegram_poll_state(BOT_KEY).expect("state"),
            Some((42, Some("read timeout".into())))
        );

        store
            .set_telegram_poll_state(BOT_KEY, 43, None, BASE + 2)
            .expect("clear the error");
        assert_eq!(
            store.telegram_poll_state(BOT_KEY).expect("state"),
            Some((43, None))
        );

        assert!(matches!(
            store.set_telegram_poll_state(BOT_KEY, -1, None, BASE + 3),
            Err(StoreError::ResidentInvalidValue { .. })
        ));

        cleanup(store, &path);
    }
}

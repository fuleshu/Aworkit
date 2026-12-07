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
    NewQueueItem, PauseReason, QueueItem, QueueOrigin, QueueSnapshot, QueueStatus, ResidentRecord,
    ResidentSource, ResidentSourceIdMapping, ResidentSourceKind, ResidentState, ResidentUsage,
    RestartOutcome, RestartResidentRequest, UsageAccrual, UsageAccrualRequest, UsageScan,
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

//! Resident command surface, events and read model.
//!
//! A Resident is an ordinary Chat stream with `chat_streams.mode = 'resident'`
//! plus the operational rows owned by `aworkit_local_store::ResidentStore`.
//! This module owns the desktop-facing lifecycle: creation, pause/resume, stop,
//! queue clearing, source CRUD, settings and the snapshot read model.
//!
//! Deliberately absent: the pass driver that dispatches a synthesized command,
//! the trigger supervisor (timers, watchers, HTTP server) and any UI. Those are
//! later Resident iterations and must reuse this surface rather than duplicate
//! its validation or its events.

mod budget;
mod capabilities;
mod commands;
mod outcome;
mod pass;
mod snapshot;
mod sources;
mod supervisor;
mod types;

use aworkit_local_store::ResidentState;

use super::dto::{UiCommandInput, UiCommandReceipt};
use super::service::DesktopRuntime;
pub(crate) use capabilities::{
    is_forbidden as is_forbidden_capability, refusal as capability_refusal, reject_approval_nodes,
    retain_allowed,
};
pub(crate) use commands::dispatch as dispatch_resident_command;
pub(crate) use commands::{bind_start_to_resident, gate_manual_input};
pub(crate) use snapshot::chat_summaries;
pub(crate) use sources::{HttpRegistry, WatchRegistry};
pub use supervisor::ResidentSupervisor;
pub(crate) use types::RESIDENT_BRANCH_ID;
pub use types::{
    ResidentChatSummaryDto, ResidentQueueItemViewDto, ResidentQueueViewDto, ResidentSnapshotDto,
    ResidentSourceViewDto, ResidentUsageViewDto, ResidentViewDto,
};

/// Whether an action belongs to the Resident command surface.
///
/// These actions never run a pass. They are dispatched as navigation so they
/// never wait behind the Chat command lease a running pass holds. `resident_run_now`
/// belongs here for the same reason: it only admits a queue item, and the
/// supervisor dispatches it on the next tick.
pub(crate) fn is_resident_action(action: &str) -> bool {
    matches!(
        action,
        "new_resident"
            | "resident_pause"
            | "resident_resume"
            | "resident_stop_pass"
            | "resident_stop_all"
            | "resident_clear_queue"
            | "resident_run_now"
            | "resident_source_upsert"
            | "resident_source_delete"
            | "resident_settings_update"
            | "resident_telegram_update"
            | "resident_restart"
    )
}

/// Runs one Resident action after `command_fenced` has validated the envelope
/// and fingerprinted the command.
pub(crate) fn dispatch(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    commands::dispatch(runtime, input, fingerprint)
}

impl DesktopRuntime {
    /// Whether this Chat stream is a Resident.
    ///
    /// The definition is the stream's own `mode`, never a caller's belief: the
    /// pass paths that must refuse a human-in-the-loop capability ask this, so a
    /// Chat and a Resident using the same workflow are decided differently.
    pub(crate) fn is_resident_chat(&self, chat_id: &str) -> Result<bool, String> {
        self.residents
            .stream_mode(chat_id, types::RESIDENT_BRANCH_ID)
            .map(|mode| mode.as_deref() == Some("resident"))
            .map_err(|error| error.to_string())
    }

    /// Full read model for one Resident, including the local API address while
    /// its listener is bound.
    pub fn resident_snapshot(&self, chat_id: &str) -> Result<ResidentSnapshotDto, String> {
        snapshot::snapshot(self, chat_id)
    }

    /// Chat IDs of Residents that Stop all must signal through the cancellation
    /// controller.
    ///
    /// A pass is in flight when the durable row is `running` (a supervisor pass)
    /// or when the Chat command registry holds an active command for the Chat (a
    /// manual composer pass, which leaves the row `idle`). The host asks this
    /// before dispatching `resident_stop_all`, so every live pass is signalled
    /// before the command takes the runtime lock — including a manual pass the
    /// command itself could only reach after acquiring it.
    pub fn stop_all_resident_chat_ids(&self) -> Result<Vec<String>, String> {
        let active = self.chat_commands().active_ids();
        Ok(self
            .residents
            .list_residents()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|record| {
                record.state == ResidentState::Running
                    || active.iter().any(|chat_id| chat_id == &record.chat_id)
            })
            .map(|record| record.chat_id)
            .collect())
    }
}

#[cfg(test)]
mod tests;

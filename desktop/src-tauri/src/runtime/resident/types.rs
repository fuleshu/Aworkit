//! Resident command payloads and read models.
//!
//! These types cross the desktop command/IPC boundary only. The durable
//! operational facts stay in the Resident store; the canonical conversation
//! stays in the ordinary Chat stream.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Residents live in the single canonical Chat branch.
pub(crate) const RESIDENT_BRANCH_ID: &str = "main";

/// The full Resident read model behind `resident_snapshot`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentSnapshotDto {
    pub resident: ResidentViewDto,
    pub sources: Vec<ResidentSourceViewDto>,
    pub queue: ResidentQueueViewDto,
    pub usage_today: ResidentUsageViewDto,
    /// Address of the local API listener, e.g. `http://127.0.0.1:8765`, while it
    /// is bound; `None` when no Resident currently wants it.
    pub api_address: Option<String>,
    /// True when a usage row accrued today named a model without a complete
    /// price pair, so the daily ceiling cannot account for its cost.
    pub unpriced: bool,
}

/// One Resident row as the panel renders it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentViewDto {
    pub chat_id: String,
    pub run_id: String,
    pub title: String,
    pub workflow_id: String,
    pub project_id: Option<String>,
    pub state: String,
    pub pause_reason: Option<String>,
    pub pause_detail: Option<String>,
    pub provider_failure_streak: u32,
    pub provider_retry_limit: u32,
    pub daily_budget_usd_per_day: Option<f64>,
    /// The Resident's standing prompt, if any.
    ///
    /// Every timer, watch source and Run now click uses it unless the trigger
    /// carries a template of its own. Empty or blank text is stored as no
    /// prompt at all.
    pub prompt: Option<String>,
    pub created_at_epoch_ms: i64,
    pub updated_at_epoch_ms: i64,
    pub last_pass_started_at_epoch_ms: Option<i64>,
    pub last_pass_finished_at_epoch_ms: Option<i64>,
    pub last_pass_outcome: Option<String>,
}

/// One instance-level trigger source.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentSourceViewDto {
    pub source_id: String,
    pub kind: String,
    pub enabled: bool,
    pub config: Value,
    pub prompt: Option<String>,
    pub next_due_at_epoch_ms: Option<i64>,
    pub last_fired_at_epoch_ms: Option<i64>,
    /// When the running filesystem watcher for this source started.
    ///
    /// In-memory only: a restart begins a new watching window, and events
    /// missed while the application was closed are never replayed. `None` for
    /// every kind that keeps no watcher, and for a watch source that is not
    /// currently armed.
    pub watching_since_epoch_ms: Option<i64>,
}

/// The running pass and the prompts waiting behind it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentQueueViewDto {
    pub pending_count: u32,
    pub running: Option<ResidentQueueItemViewDto>,
    pub pending: Vec<ResidentQueueItemViewDto>,
}

/// One durable queue row.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentQueueItemViewDto {
    pub item_id: String,
    pub source_id: Option<String>,
    pub origin: String,
    pub group_key: Option<String>,
    pub prompt: String,
    pub prompt_preview: String,
    pub payload: Value,
    pub status: String,
    pub prompt_id: Option<String>,
    pub created_at_epoch_ms: i64,
    pub started_at_epoch_ms: Option<i64>,
}

/// Today's accrual for one Resident.
///
/// The budget fields let the panel render progress and the remaining amount
/// without recomputing either: `total_micros` is what the day has spent,
/// `budget_micros` the ceiling (absent when no budget is set), and
/// `remaining_micros` what is left before dispatch pauses.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentUsageViewDto {
    pub local_day: String,
    pub model_micros: i64,
    pub tool_micros: i64,
    pub total_micros: i64,
    pub passes: u32,
    pub budget_micros: Option<i64>,
    pub remaining_micros: Option<i64>,
}

/// Compact per-Resident portion of one sidebar row.
///
/// The ordinary Chat list keeps its own fields; a Resident row carries this
/// summary so the UI can render state, wait reason, queue depth and next wake
/// without a second list surface.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentChatSummaryDto {
    pub state: String,
    pub pause_reason: Option<String>,
    pub queue_depth: u32,
    pub next_due_at_epoch_ms: Option<i64>,
}

/// Request payload for creating one Resident.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NewResidentRequestDto {
    pub title: String,
    pub workflow_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub daily_budget_usd_per_day: Option<f64>,
    #[serde(default)]
    pub provider_retry_limit: Option<u32>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub sources: Vec<ResidentSourceInputDto>,
}

/// One initial or updated trigger source.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ResidentSourceInputDto {
    #[serde(default)]
    pub source_id: Option<String>,
    pub kind: String,
    #[serde(default = "empty_object")]
    pub config: Value,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

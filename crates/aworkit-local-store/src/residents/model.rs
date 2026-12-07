//! Resident domain types, admission errors, and structural validation.
//!
//! These types describe operational Resident facts only. The canonical
//! conversation remains an ordinary Chat stream; a Resident row points at that
//! stream and never owns a second history.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::StoreError;

/// Maximum accepted prompt text, measured in UTF-8 bytes.
pub(crate) const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum accepted Resident standing prompt, measured in UTF-8 bytes.
///
/// The standing prompt renders through the same per-trigger helper as a source
/// template, so it shares that helper's rendered bound.
pub(crate) const MAX_RESIDENT_PROMPT_BYTES: usize = 8 * 1024;
/// Maximum accepted Resident title, measured in characters.
pub(crate) const MAX_TITLE_CHARS: usize = 200;
/// Maximum serialized queue payload accepted from a trigger source.
pub(crate) const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
/// Maximum pending queue depth per Resident.
pub(crate) const PENDING_QUEUE_LIMIT: u32 = 100;
/// Maximum accepted group key length, measured in bytes.
pub(crate) const MAX_GROUP_KEY_BYTES: usize = 256;
/// Maximum accepted pause detail length, measured in bytes.
pub(crate) const MAX_PAUSE_DETAIL_BYTES: usize = 4 * 1024;
/// Maximum accepted last-pass outcome length, measured in bytes.
pub(crate) const MAX_PASS_OUTCOME_BYTES: usize = 128;
/// Maximum accepted local-day key length, measured in bytes.
pub(crate) const MAX_LOCAL_DAY_BYTES: usize = 32;
/// Maximum accepted Telegram delivery text, measured in UTF-8 bytes.
///
/// Telegram's own message bound is 4096 characters, but a delivery may carry a
/// multi-byte answer the sender already split; the row keeps one bounded chunk.
pub const MAX_TELEGRAM_TEXT_BYTES: usize = 16 * 1024;
/// Maximum recorded delivery attempts before a row must be marked failed.
pub const MAX_TELEGRAM_ATTEMPTS: u32 = 100;
/// Maximum accepted bot key length, measured in bytes.
pub(crate) const MAX_TELEGRAM_BOT_KEY_BYTES: usize = 256;
/// Maximum accepted Telegram chat id length, measured in bytes.
pub(crate) const MAX_TELEGRAM_CHAT_ID_BYTES: usize = 64;
/// Maximum accepted stored Telegram error detail, measured in bytes.
pub(crate) const MAX_TELEGRAM_ERROR_BYTES: usize = 4 * 1024;
/// Maximum accepted Telegram bot username length, measured in bytes.
pub(crate) const MAX_TELEGRAM_BOT_USERNAME_BYTES: usize = 64;

/// Lifecycle state of one Resident.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidentState {
    /// Sources accept work and a pending item is dispatched immediately.
    Idle,
    /// One pass is in flight; further triggers queue.
    Running,
    /// Dispatch is suspended; the queue is preserved.
    Paused,
    /// Terminal state; sources stop and pending work is dropped.
    Completed,
    /// Terminal state of a Run a Restart replaced.
    ///
    /// The conversation, evidence and queue history stay inspectable, but the
    /// Run accepts no trigger and no manual input; a later Run carries the
    /// Resident forward.
    Superseded,
}

impl ResidentState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Superseded => "superseded",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "superseded" => Ok(Self::Superseded),
            other => Err(invalid_stored("residents.state", other)),
        }
    }

    /// Whether a pass may still be claimed for this state.
    #[must_use]
    pub fn accepts_triggers(self) -> bool {
        matches!(self, Self::Idle | Self::Running)
    }
}

/// Why dispatch is suspended. A pause never aborts an in-flight pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// The user asked to pause.
    User,
    /// The provider failed beyond the Resident's retry bound.
    ProviderFailure,
    /// Workflow, model tier, tool, or node configuration cannot resolve.
    Configuration,
    /// The daily budget ceiling was reached.
    Budget,
    /// A watch root or the API listener cannot be established.
    Dependency,
    /// The application stopped in the middle of a pass.
    Interrupted,
}

impl PauseReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::ProviderFailure => "provider_failure",
            Self::Configuration => "configuration",
            Self::Budget => "budget",
            Self::Dependency => "dependency",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "user" => Ok(Self::User),
            "provider_failure" => Ok(Self::ProviderFailure),
            "configuration" => Ok(Self::Configuration),
            "budget" => Ok(Self::Budget),
            "dependency" => Ok(Self::Dependency),
            "interrupted" => Ok(Self::Interrupted),
            other => Err(invalid_stored("residents.pause_reason", other)),
        }
    }
}

/// Instance-level trigger source kind. Workflows never carry these.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidentSourceKind {
    /// Fixed-rate interval wake-ups persisted as a next-due cursor.
    Interval,
    /// Filesystem watcher over one configured root.
    Watch,
    /// Local HTTP API prompt admission.
    Api,
}

impl ResidentSourceKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Watch => "watch",
            Self::Api => "api",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "interval" => Ok(Self::Interval),
            "watch" => Ok(Self::Watch),
            "api" => Ok(Self::Api),
            other => Err(invalid_stored("resident_sources.kind", other)),
        }
    }
}

/// Who produced a queued prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueOrigin {
    Interval,
    Watch,
    Api,
    Manual,
    Telegram,
}

impl QueueOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Watch => "watch",
            Self::Api => "api",
            Self::Manual => "manual",
            Self::Telegram => "telegram",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "interval" => Ok(Self::Interval),
            "watch" => Ok(Self::Watch),
            "api" => Ok(Self::Api),
            "manual" => Ok(Self::Manual),
            "telegram" => Ok(Self::Telegram),
            other => Err(invalid_stored("resident_queue.origin", other)),
        }
    }
}

/// Durable operational status of one queued prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Superseded,
    Dropped,
    Cancelled,
}

impl QueueStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Superseded => "superseded",
            Self::Dropped => "dropped",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns true for a status a running item may settle into.
    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Superseded | Self::Dropped | Self::Cancelled
        )
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "superseded" => Ok(Self::Superseded),
            "dropped" => Ok(Self::Dropped),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(invalid_stored("resident_queue.status", other)),
        }
    }
}

/// Request to create one Resident over an existing or new Chat stream.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateResidentRequest {
    pub chat_id: String,
    pub branch_id: String,
    pub title: String,
    pub workflow_id: String,
    pub project_id: Option<String>,
    pub daily_budget_micros: Option<i64>,
    pub provider_retry_limit: u32,
    /// The Resident's standing prompt. Empty or whitespace-only text is stored
    /// as no prompt at all, so "absent" has exactly one representation.
    pub prompt: Option<String>,
    pub created_at_epoch_ms: i64,
}

/// Request to restart one Resident into a fresh Chat/Run.
///
/// The caller derives the new Chat identity and every new source identity from
/// its command ID, so a retried command produces the same request. The store
/// copies the configuration, sources and today's usage in one transaction and
/// leaves the old Run superseded.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartResidentRequest {
    pub old_chat_id: String,
    pub old_branch_id: String,
    pub new_chat_id: String,
    pub new_branch_id: String,
    /// One entry per existing source. The mapping must cover every source
    /// exactly once; an incomplete or duplicated mapping writes nothing.
    pub source_ids: Vec<ResidentSourceIdMapping>,
    /// The host-local day whose usage row is copied to the new Run.
    pub local_day: String,
    pub at_epoch_ms: i64,
}

/// The new identity of one copied source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentSourceIdMapping {
    pub old_source_id: String,
    pub new_source_id: String,
}

/// Result of one atomic restart.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartOutcome {
    /// The new Run.
    pub resident: ResidentRecord,
    /// The sources copied to the new Run, in the old Run's order.
    pub sources: Vec<ResidentSource>,
    /// Pending prompts the old Run dropped as part of becoming superseded.
    pub dropped_items: u64,
}

/// Durable Resident settings and pass bookkeeping.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentRecord {
    pub chat_id: String,
    pub branch_id: String,
    pub title: String,
    pub workflow_id: String,
    pub project_id: Option<String>,
    pub state: ResidentState,
    pub pause_reason: Option<PauseReason>,
    pub pause_detail: Option<String>,
    pub provider_failure_streak: u32,
    pub daily_budget_micros: Option<i64>,
    pub provider_retry_limit: u32,
    /// The standing prompt every trigger uses when it has no template of its
    /// own. `None` means the trigger's deterministic default applies.
    pub prompt: Option<String>,
    /// Opaque vault reference of the bot token bound to this Run.
    ///
    /// The token itself never reaches the store; only this binding does.
    pub telegram_credential_ref: Option<String>,
    /// The bound bot's username, for display and for recognising its own
    /// messages in an inbound update.
    pub telegram_bot_username: Option<String>,
    /// The paired Telegram DM chat id deliveries are sent to.
    pub telegram_chat_id: Option<String>,
    /// The single Telegram user id allowed to talk to the bot.
    pub telegram_paired_user_id: Option<String>,
    /// True when this Run delivers to Telegram. A binding may be recorded
    /// while delivery stays off.
    pub telegram_enabled: bool,
    pub created_at_epoch_ms: i64,
    pub updated_at_epoch_ms: i64,
    pub last_pass_started_at_epoch_ms: Option<i64>,
    pub last_pass_finished_at_epoch_ms: Option<i64>,
    pub last_pass_outcome: Option<String>,
    /// Highest committed sequence already priced into `resident_usage`.
    ///
    /// Accounting reads the canonical stream after this cursor, so a restart or
    /// a crash can never price the same model call twice.
    pub usage_cursor_sequence: u64,
    /// The local day whose 80% warning was already appended, if any.
    pub budget_warning_day: Option<String>,
    /// True when a usage row priced this day named a model without a complete
    /// price pair, so the accrued total cannot account for it.
    pub unpriced_usage: bool,
}

/// The per-Run Telegram binding, as one value the settings command replaces.
///
/// The struct exists so [`ResidentStore::update_resident_telegram`] keeps a
/// readable signature, and so the UI can serialize the binding on its own.
/// `deny_unknown_fields` makes a renamed or misspelled key a parse error rather
/// than a silently dropped setting.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResidentTelegramSettings {
    pub telegram_credential_ref: Option<String>,
    pub telegram_bot_username: Option<String>,
    pub telegram_chat_id: Option<String>,
    pub telegram_paired_user_id: Option<String>,
    pub telegram_enabled: bool,
}

/// Durable state of one Telegram delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramDeliveryState {
    /// Waiting for its `next_attempt_at_epoch_ms`.
    Pending,
    /// Telegram accepted the message; the row is prunable history.
    Delivered,
    /// The retry bound was exhausted or the error is terminal.
    Failed,
}

impl TelegramDeliveryState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "pending" => Ok(Self::Pending),
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            other => Err(invalid_stored("telegram_delivery.state", other)),
        }
    }
}

/// A delivery proposed for the queue. The store assigns nothing from the clock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTelegramDelivery {
    pub delivery_id: String,
    /// The bot this row belongs to, e.g. `resident:<chat>/<branch>`.
    pub bot_key: String,
    pub chat_id: String,
    pub text: String,
    pub next_attempt_at_epoch_ms: i64,
    pub created_at_epoch_ms: i64,
}

/// One queued or settled delivery row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramDeliveryRow {
    pub delivery_id: String,
    pub bot_key: String,
    pub chat_id: String,
    pub text: String,
    pub attempts: u32,
    /// When the row becomes due again; on a settled row it records when that
    /// terminal transition happened.
    pub next_attempt_at_epoch_ms: i64,
    pub created_at_epoch_ms: i64,
    pub state: TelegramDeliveryState,
    pub last_error: Option<String>,
}

/// One instance-level trigger source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentSource {
    pub source_id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub kind: ResidentSourceKind,
    pub enabled: bool,
    pub config: Value,
    pub prompt: Option<String>,
    pub next_due_at_epoch_ms: Option<i64>,
    pub last_fired_at_epoch_ms: Option<i64>,
    pub created_at_epoch_ms: i64,
}

/// A prompt proposed for admission. The store assigns nothing from the clock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewQueueItem {
    pub item_id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub source_id: Option<String>,
    pub origin: QueueOrigin,
    pub group_key: Option<String>,
    pub prompt: String,
    pub payload: Value,
    pub prompt_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub callback_url: Option<String>,
    pub created_at_epoch_ms: i64,
}

/// One durable queue row, including terminal and superseded history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub item_id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub source_id: Option<String>,
    pub origin: QueueOrigin,
    pub group_key: Option<String>,
    pub prompt: String,
    pub payload: Value,
    pub status: QueueStatus,
    pub superseded_by: Option<String>,
    pub prompt_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub callback_url: Option<String>,
    pub created_at_epoch_ms: i64,
    pub started_at_epoch_ms: Option<i64>,
    pub finished_at_epoch_ms: Option<i64>,
    pub result_text: Option<String>,
    pub result_sequence_start: Option<u64>,
    pub result_sequence_end: Option<u64>,
    pub error: Option<String>,
}

/// Result of one atomic admission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmitOutcome {
    /// The inserted item, or the original item for an idempotent replay.
    pub item: QueueItem,
    /// Pending items atomically superseded by this admission.
    pub superseded_item_ids: Vec<String>,
    /// True when `idempotency_key` matched an existing prompt.
    pub duplicate: bool,
}

/// Bounded queue view used by the command surface and API read route.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot {
    pub pending_count: u32,
    pub running: Option<QueueItem>,
    pub pending: Vec<QueueItem>,
}

/// What startup recovery changed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptedRecovery {
    /// Running queue items marked failed with error `interrupted`.
    pub failed_item_ids: Vec<String>,
    /// True when a `running` Resident row became `paused(interrupted)`.
    pub resident_paused: bool,
}

/// Accrued per-day cost and pass count for one Resident.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentUsage {
    pub chat_id: String,
    pub branch_id: String,
    pub local_day: String,
    pub model_micros: i64,
    pub tool_micros: i64,
    pub passes: u32,
}

/// One committed `span.usage` row read for accounting.
///
/// The model identity travels with the evidence: accounting never guesses which
/// settings model a usage row belongs to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommittedUsage {
    pub sequence: u64,
    /// The acting model's id, absent on evidence committed before the field
    /// existed or by an adapter that named no model.
    pub model_id: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One bounded read of the canonical stream after a Resident's usage cursor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageScan {
    /// Model usage rows in sequence order.
    pub usage: Vec<CommittedUsage>,
    /// Accepted passes (`message.user`) found in the same window.
    pub pass_starts: u32,
    /// The highest sequence read, or the cursor when the window was empty. A
    /// later scan resumes strictly after it.
    pub scanned_through: u64,
}

/// One atomic accrual of a scanned window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAccrualRequest {
    pub chat_id: String,
    pub branch_id: String,
    pub local_day: String,
    /// The cursor the scan started from. A mismatch means another call already
    /// accrued this window, so the accrual is refused instead of double-counted.
    pub expected_cursor_sequence: u64,
    pub scanned_through: u64,
    pub model_micros: i64,
    pub tool_micros: i64,
    pub passes: u32,
    /// True when any scanned usage row named a model with no complete price
    /// pair, so the day's total is honest about being incomplete.
    pub unpriced: bool,
    pub at_epoch_ms: i64,
}

/// The day's totals after one accrual, with the cursor it advanced to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAccrual {
    pub usage: ResidentUsage,
    pub cursor_sequence: u64,
    /// True when this accrual started a new local day and therefore cleared the
    /// previous day's warning marker and unpriced flag.
    pub day_reset: bool,
}

/// Typed refusal from admission. The caller maps [`AdmitError::QueueFull`] to a
/// 429/refusal answer; no partial queue write survives a refusal.
#[derive(Debug, Error)]
pub enum AdmitError {
    #[error("Resident queue is full at {limit} pending items")]
    QueueFull { limit: u32 },
    #[error("Resident prompt exceeds the {limit_bytes}-byte bound")]
    PromptTooLarge { limit_bytes: usize },
    #[error("Resident admission value is invalid for {field}: {reason}")]
    InvalidValue { field: &'static str, reason: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl AdmitError {
    pub(crate) fn invalid(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidValue {
            field,
            reason: reason.into(),
        }
    }

    /// Maps store-level admission refusals into their caller-facing form.
    pub(crate) fn from_store(error: StoreError) -> Self {
        match error {
            StoreError::ResidentQueueFull { limit } => Self::QueueFull { limit },
            StoreError::ResidentPromptTooLarge { limit_bytes } => {
                Self::PromptTooLarge { limit_bytes }
            }
            other => Self::Store(other),
        }
    }
}

impl From<rusqlite::Error> for AdmitError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(StoreError::Sql(error))
    }
}

impl From<std::io::Error> for AdmitError {
    fn from(error: std::io::Error) -> Self {
        Self::Store(StoreError::Io(error))
    }
}

impl From<serde_json::Error> for AdmitError {
    fn from(error: serde_json::Error) -> Self {
        Self::Store(StoreError::Json(error))
    }
}

pub(crate) fn invalid_stored(field: &'static str, value: &str) -> StoreError {
    StoreError::ResidentInvalidValue {
        field,
        reason: format!("unknown stored value {value:?}"),
    }
}

pub(crate) fn invalid_value(field: &'static str, reason: impl Into<String>) -> StoreError {
    StoreError::ResidentInvalidValue {
        field,
        reason: reason.into(),
    }
}

/// Maps a refused interval schedule into the store's invalid-value error.
///
/// The schedule parser names the exact JSON path it refused, so a caller sees
/// `config.schedule.at` and not a generic "invalid config".
fn invalid_schedule(error: super::schedule::InvalidSchedule) -> StoreError {
    invalid_value(error.field, error.reason)
}

/// Identifiers follow the same portable shape as the canonical ledger.
pub(crate) fn validate_identifier(field: &'static str, value: &str) -> Result<(), StoreError> {
    let valid = (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(invalid_value(
            field,
            "must be 1-128 ASCII letters, digits, '.', '_' or '-'",
        ))
    }
}

pub(crate) fn validate_title(title: &str) -> Result<(), StoreError> {
    if title.trim().is_empty() {
        return Err(invalid_value("title", "must not be empty"));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(invalid_value(
            "title",
            format!("must be at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_prompt(prompt: &str) -> Result<(), StoreError> {
    if prompt.trim().is_empty() {
        return Err(invalid_value("prompt", "must not be empty"));
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(StoreError::ResidentPromptTooLarge {
            limit_bytes: MAX_PROMPT_BYTES,
        });
    }
    Ok(())
}

/// Normalizes and validates the Resident's standing prompt.
///
/// `None` and whitespace-only text both mean "no standing prompt", so a cleared
/// setting has one stored representation. A prompt that carries a NUL byte is
/// refused because SQLite text cannot round-trip it, and text beyond
/// [`MAX_RESIDENT_PROMPT_BYTES`] is refused before it is stored.
pub(crate) fn normalize_resident_prompt(
    prompt: Option<&str>,
) -> Result<Option<String>, StoreError> {
    let Some(prompt) = prompt else {
        return Ok(None);
    };
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Ok(None);
    }
    if prompt.contains('\0') {
        return Err(invalid_value("prompt", "must not contain a NUL byte"));
    }
    if prompt.len() > MAX_RESIDENT_PROMPT_BYTES {
        return Err(invalid_value(
            "prompt",
            format!("must be at most {MAX_RESIDENT_PROMPT_BYTES} bytes"),
        ));
    }
    Ok(Some(prompt.to_owned()))
}

/// Normalizes and validates one optional Telegram binding value.
fn validate_telegram_field(
    field: &'static str,
    value: Option<&str>,
    max_bytes: usize,
) -> Result<(), StoreError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_empty() {
        return Err(invalid_value(field, "must not be empty when present"));
    }
    if value.contains('\0') {
        return Err(invalid_value(field, "must not contain a NUL byte"));
    }
    if value.len() > max_bytes {
        return Err(invalid_value(
            field,
            format!("must be at most {max_bytes} bytes"),
        ));
    }
    Ok(())
}

/// Validates a per-Run Telegram binding before it is stored.
pub(crate) fn validate_telegram_settings(
    settings: &ResidentTelegramSettings,
) -> Result<(), StoreError> {
    validate_telegram_field(
        "telegram_credential_ref",
        settings.telegram_credential_ref.as_deref(),
        MAX_TELEGRAM_BOT_KEY_BYTES,
    )?;
    validate_telegram_field(
        "telegram_bot_username",
        settings.telegram_bot_username.as_deref(),
        MAX_TELEGRAM_BOT_USERNAME_BYTES,
    )?;
    validate_telegram_field(
        "telegram_chat_id",
        settings.telegram_chat_id.as_deref(),
        MAX_TELEGRAM_CHAT_ID_BYTES,
    )?;
    validate_telegram_field(
        "telegram_paired_user_id",
        settings.telegram_paired_user_id.as_deref(),
        MAX_TELEGRAM_CHAT_ID_BYTES,
    )
}

/// Validates the bot key that scopes poll state and delivery rows.
///
/// The key is a caller-composed name such as `resident:<chat>/<branch>`, so it
/// is only bounded, never restricted to the identifier character set.
pub(crate) fn validate_telegram_bot_key(bot_key: &str) -> Result<(), StoreError> {
    validate_telegram_field("bot_key", Some(bot_key), MAX_TELEGRAM_BOT_KEY_BYTES)
}

/// Validates the DM chat id a delivery is addressed to.
pub(crate) fn validate_telegram_chat_id(chat_id: &str) -> Result<(), StoreError> {
    validate_telegram_field("chat_id", Some(chat_id), MAX_TELEGRAM_CHAT_ID_BYTES)
}

/// Validates one delivery's text.
///
/// The bound is enforced here so no caller can store an unbounded answer. This
/// function never inspects the content for secrets: keeping bot tokens out of
/// delivery text is the sender's responsibility, and a false positive here
/// would silently drop a legitimate message.
pub(crate) fn validate_telegram_text(text: &str) -> Result<(), StoreError> {
    if text.is_empty() {
        return Err(invalid_value("text", "must not be empty"));
    }
    if text.contains('\0') {
        return Err(invalid_value("text", "must not contain a NUL byte"));
    }
    if text.len() > MAX_TELEGRAM_TEXT_BYTES {
        return Err(invalid_value(
            "text",
            format!("must be at most {MAX_TELEGRAM_TEXT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Validates an optional stored delivery error detail.
pub(crate) fn validate_telegram_error(error: Option<&str>) -> Result<(), StoreError> {
    validate_telegram_field("last_error", error, MAX_TELEGRAM_ERROR_BYTES)
}

pub(crate) fn validate_pause_detail(detail: Option<&str>) -> Result<(), StoreError> {
    if let Some(detail) = detail {
        if detail.len() > MAX_PAUSE_DETAIL_BYTES {
            return Err(invalid_value(
                "pause_detail",
                format!("must be at most {MAX_PAUSE_DETAIL_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_pass_outcome(outcome: Option<&str>) -> Result<(), StoreError> {
    if let Some(outcome) = outcome {
        if outcome.is_empty() || outcome.len() > MAX_PASS_OUTCOME_BYTES {
            return Err(invalid_value(
                "last_pass_outcome",
                format!("must be 1-{MAX_PASS_OUTCOME_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_local_day(local_day: &str) -> Result<(), StoreError> {
    let shape_valid = (10..=MAX_LOCAL_DAY_BYTES).contains(&local_day.len())
        && local_day
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-');
    if shape_valid {
        Ok(())
    } else {
        Err(invalid_value(
            "local_day",
            "must be a short numeric host-local date key",
        ))
    }
}

pub(crate) fn validate_epoch_ms(field: &'static str, value: i64) -> Result<(), StoreError> {
    if value < 0 {
        Err(invalid_value(
            field,
            "must be a non-negative epoch millisecond",
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn validate_optional_epoch_ms(
    field: &'static str,
    value: Option<i64>,
) -> Result<(), StoreError> {
    match value {
        Some(value) => validate_epoch_ms(field, value),
        None => Ok(()),
    }
}

pub(crate) fn validate_group_key(group_key: Option<&str>) -> Result<(), StoreError> {
    let Some(group_key) = group_key else {
        return Ok(());
    };
    if group_key.is_empty() || group_key.len() > MAX_GROUP_KEY_BYTES {
        return Err(invalid_value(
            "group_key",
            format!("must be 1-{MAX_GROUP_KEY_BYTES} bytes"),
        ));
    }
    // `manual:` carries the Chat id, so every Run-now admission of one Resident
    // collapses into the same group: repeated clicks while a manual prompt is
    // still pending become one extra run instead of a stack of them (v2 §2).
    let namespaced = ["tick:", "watch:", "api:", "manual:"]
        .iter()
        .any(|prefix| group_key.starts_with(prefix) && group_key.len() > prefix.len());
    if namespaced {
        Ok(())
    } else {
        Err(invalid_value(
            "group_key",
            "must be namespaced as tick:<source>, watch:<source>, api:<caller> or manual:<chat>",
        ))
    }
}

pub(crate) fn validate_payload(payload: &Value) -> Result<(), StoreError> {
    if !payload.is_object() {
        return Err(invalid_value("payload", "must be a JSON object"));
    }
    let bytes = serde_json::to_vec(payload)?;
    if bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(invalid_value(
            "payload",
            format!("must be at most {MAX_PAYLOAD_BYTES} bytes when serialized"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_config(kind: ResidentSourceKind, config: &Value) -> Result<(), StoreError> {
    let Some(config) = config.as_object() else {
        return Err(invalid_value("config", "must be a JSON object"));
    };
    match kind {
        ResidentSourceKind::Interval => {
            // One parser for both shapes: the v2 `schedule` object and the
            // legacy `intervalSeconds`, which means `every n seconds`.
            super::schedule::interval_schedule(config).map_err(invalid_schedule)?;
            super::schedule::jitter_seconds(config).map_err(invalid_schedule)?;
        }
        ResidentSourceKind::Watch => {
            let root = config
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_value("config.root", "is required and must be a path"))?;
            if !std::path::Path::new(root).is_absolute() {
                return Err(invalid_value("config.root", "must be an absolute path"));
            }
            if let Some(recursive) = config.get("recursive") {
                if !recursive.is_boolean() {
                    return Err(invalid_value("config.recursive", "must be a boolean"));
                }
            }
            if let Some(globs) = config.get("ignoreGlobs") {
                let valid = globs
                    .as_array()
                    .is_some_and(|entries| entries.iter().all(Value::is_string));
                if !valid {
                    return Err(invalid_value(
                        "config.ignoreGlobs",
                        "must be an array of strings",
                    ));
                }
            }
            if let Some(settle) = config.get("settleMs") {
                let settle = settle
                    .as_u64()
                    .ok_or_else(|| invalid_value("config.settleMs", "must be an integer"))?;
                if !(100..=10_000).contains(&settle) {
                    return Err(invalid_value(
                        "config.settleMs",
                        "must be between 100 and 10000",
                    ));
                }
            }
        }
        ResidentSourceKind::Api => {}
    }
    Ok(())
}

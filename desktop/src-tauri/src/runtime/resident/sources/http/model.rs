//! JSON request and response DTOs of the local Resident API.
//!
//! Everything here is wire shape only. The durable facts stay in the Resident
//! store, so a response always restates a committed row instead of inventing
//! state the store does not know.
//!
//! Conventions: camelCase keys, epoch milliseconds for every instant, JSON
//! `null` for an absent optional value, and no absolute host path, credential
//! or token anywhere in a response.

use aworkit_local_store::QueueItem;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Largest accepted request body, in bytes (specification §7).
pub(crate) const MAX_BODY_BYTES: usize = 256 * 1024;
/// Longest accepted caller group key, in bytes. The stored key is namespaced
/// with `api:` and the store bounds the whole key at 256 bytes.
pub(crate) const MAX_GROUP_KEY_BYTES: usize = 200;
/// Longest accepted idempotency key, measured in bytes: the store's own bound.
pub(crate) const MAX_IDEMPOTENCY_KEY_BYTES: usize = 256;
/// Longest accepted callback URL, measured in bytes: the store's own bound.
pub(crate) const MAX_CALLBACK_URL_BYTES: usize = 2048;
/// Longest identifier segment accepted from a request path.
const MAX_IDENTIFIER_BYTES: usize = 128;

/// `GET /v1/health`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HealthResponse {
    pub ok: bool,
    pub version: String,
    pub residents: u32,
}

/// `GET /v1/residents`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResidentListResponse {
    pub residents: Vec<ResidentSummary>,
}

/// One Resident row as the API lists it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResidentSummary {
    pub id: String,
    pub title: String,
    pub state: String,
    pub pause_reason: Option<String>,
    pub queue_depth: u32,
    pub next_wake_at: Option<i64>,
}

/// `POST /v1/residents/{id}/prompts`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CreatePromptRequest {
    pub prompt: String,
    #[serde(default)]
    pub group_key: Option<String>,
    #[serde(default)]
    pub callback_url: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// The accepted-prompt answer.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptAcceptedResponse {
    pub prompt_id: String,
    pub status: String,
    pub queue_depth: u32,
    #[serde(skip_serializing_if = "is_false")]
    pub duplicate: bool,
}

/// `GET /v1/residents/{id}/prompts/{promptId}`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptStatusResponse {
    pub status: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub superseded_by: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl PromptStatusResponse {
    pub(crate) fn from_item(item: &QueueItem) -> Self {
        Self {
            status: status_name(item),
            result: item.result_text.clone(),
            error: item.error.clone(),
            superseded_by: item.superseded_by.clone(),
            started_at: item.started_at_epoch_ms,
            finished_at: item.finished_at_epoch_ms,
        }
    }
}

/// `GET /v1/residents/{id}/queue`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueResponse {
    pub depth: u32,
    pub running: Option<QueueEntry>,
    pub items: Vec<QueueEntry>,
}

/// One queued prompt as the API shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueEntry {
    pub prompt_id: Option<String>,
    pub origin: String,
    pub group_key: Option<String>,
    pub prompt_preview: String,
    pub created_at: i64,
}

impl QueueEntry {
    pub(crate) fn from_item(item: &QueueItem) -> Self {
        Self {
            prompt_id: item.prompt_id.clone(),
            origin: origin_name(item),
            group_key: item.group_key.clone(),
            prompt_preview: preview(&item.prompt),
            created_at: item.created_at_epoch_ms,
        }
    }
}

/// `DELETE /v1/residents/{id}/queue`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueClearedResponse {
    pub dropped: u64,
}

/// Every error answer: a readable message, a stable machine code, and the
/// Resident state when the refusal was a lifecycle refusal.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApiErrorBody {
    pub error: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// One status and JSON body, ready for the listener to write.
///
/// Building the body inside the handler means the runtime lock is already
/// released before a byte reaches a socket.
#[derive(Clone, Debug)]
pub(crate) struct ApiResponse {
    pub status: u16,
    pub body: Value,
}

impl ApiResponse {
    pub(crate) fn ok(body: Value) -> Self {
        Self { status: 200, body }
    }

    pub(crate) fn accepted(body: Value) -> Self {
        Self { status: 202, body }
    }
}

/// One refusal, with its HTTP status, ready to be written as JSON.
#[derive(Clone, Debug)]
pub(crate) struct ApiFailure {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub state: Option<String>,
}

impl ApiFailure {
    pub(crate) fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            state: None,
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "bad_request", message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "not_found", message)
    }

    pub(crate) fn method_not_allowed() -> Self {
        Self::new(
            405,
            "method_not_allowed",
            "this path does not accept that method",
        )
    }

    pub(crate) fn unsupported_media_type() -> Self {
        Self::new(
            415,
            "unsupported_media_type",
            "a request body must be sent with Content-Type: application/json",
        )
    }

    pub(crate) fn payload_too_large() -> Self {
        Self::new(
            413,
            "payload_too_large",
            format!("the request body must be at most {MAX_BODY_BYTES} bytes"),
        )
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(500, "internal_error", message)
    }

    pub(crate) fn body(&self) -> Value {
        serde_json::to_value(ApiErrorBody {
            error: self.message.clone(),
            code: self.code.to_owned(),
            state: self.state.clone(),
        })
        .unwrap_or_else(
            |_| serde_json::json!({"error": "internal error", "code": "internal_error"}),
        )
    }
}

/// Whether one path segment is an opaque identifier.
///
/// The same portable shape the canonical ledger and the Resident store use:
/// 1-128 ASCII letters, digits, `.`, `_` or `-`. A segment is never used as a
/// filesystem path, and this rule refuses separators, empty segments and the
/// traversal names outright, so nothing about a request can address a file.
pub(crate) fn is_opaque_identifier(value: &str) -> bool {
    let shaped = (1..=MAX_IDENTIFIER_BYTES).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && value.bytes().any(|byte| byte.is_ascii_alphanumeric());
    shaped && value != "." && value != ".."
}

/// The snake_case status name the API reports.
pub(crate) fn status_name(item: &QueueItem) -> String {
    serde_json::to_value(item.status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The snake_case origin name the API reports.
pub(crate) fn origin_name(item: &QueueItem) -> String {
    serde_json::to_value(item.origin)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The one-line prompt preview a queue listing shows.
fn preview(prompt: &str) -> String {
    const PREVIEW_CHARS: usize = 160;
    let normalized = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= PREVIEW_CHARS {
        return normalized;
    }
    let mut preview = normalized.chars().take(PREVIEW_CHARS).collect::<String>();
    preview.push('…');
    preview
}

fn is_false(value: &bool) -> bool {
    !*value
}

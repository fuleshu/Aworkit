//! One handler per route of the local Resident API.
//!
//! Every handler is a thin adapter over the existing command surface and the
//! Resident store. Nothing here dispatches a pass — the supervisor claims the
//! admitted row on its next tick — and nothing here writes queue SQL.
//!
//! Lock discipline: the desktop runtime lock is taken only around store calls
//! and audit appends, always released before a response is built or written and
//! never held while waiting on anything but SQLite.

use std::sync::{Arc, Mutex};

use aworkit_local_store::{
    AdmitError, NewQueueItem, QueueOrigin, ResidentSource, ResidentState, now_epoch_ms,
};
use serde_json::{Value, json};
use tiny_http::Method;

use super::super::super::super::digest::digest_bytes;
use super::super::super::super::history::now_label;
use super::super::super::super::service::DesktopRuntime;
use super::super::super::pass;
use super::super::super::types::RESIDENT_BRANCH_ID;
use super::model::{
    ApiFailure, ApiResponse, CreatePromptRequest, HealthResponse, MAX_CALLBACK_URL_BYTES,
    MAX_GROUP_KEY_BYTES, MAX_IDEMPOTENCY_KEY_BYTES, PromptStatusResponse, QueueClearedResponse,
    QueueEntry, QueueResponse, ResidentListResponse, ResidentSummary, is_opaque_identifier,
    status_name,
};
use super::{RETAINED_TERMINAL_PROMPTS, TERMINAL_RETENTION_MS};

/// One validated route.
pub(crate) enum Route {
    Health,
    ListResidents,
    CreatePrompt {
        chat_id: String,
    },
    PromptStatus {
        chat_id: String,
        prompt_id: String,
    },
    Queue {
        chat_id: String,
    },
    ClearQueue {
        chat_id: String,
        origin: Option<QueueOrigin>,
    },
}

/// Resolves one request line to a route.
///
/// An unknown path is 404, a known path with the wrong method is 405, and an
/// identifier segment that is not an opaque token is 400 before any store call
/// happens.
pub(crate) fn route(method: &Method, url: &str) -> Result<Route, ApiFailure> {
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    };
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match segments.as_slice() {
        ["v1", "health"] => {
            only(method, Method::Get)?;
            Ok(Route::Health)
        }
        ["v1", "residents"] => {
            only(method, Method::Get)?;
            Ok(Route::ListResidents)
        }
        ["v1", "residents", id, "prompts"] => {
            let chat_id = identifier(id)?;
            only(method, Method::Post)?;
            Ok(Route::CreatePrompt { chat_id })
        }
        ["v1", "residents", id, "prompts", prompt_id] => {
            let chat_id = identifier(id)?;
            let prompt_id = identifier(prompt_id)?;
            only(method, Method::Get)?;
            Ok(Route::PromptStatus { chat_id, prompt_id })
        }
        ["v1", "residents", id, "queue"] => {
            let chat_id = identifier(id)?;
            match method {
                Method::Get => Ok(Route::Queue { chat_id }),
                Method::Delete => Ok(Route::ClearQueue {
                    chat_id,
                    origin: parse_origin(query)?,
                }),
                _ => Err(ApiFailure::method_not_allowed()),
            }
        }
        _ => Err(ApiFailure::not_found("there is no such Resident API path")),
    }
}

/// Runs one route and returns everything the listener must write.
pub(crate) fn handle(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    route: Route,
    body: Option<&[u8]>,
) -> Result<ApiResponse, ApiFailure> {
    match route {
        Route::Health => health(runtime),
        Route::ListResidents => list_residents(runtime),
        Route::CreatePrompt { chat_id } => create_prompt(runtime, &chat_id, body),
        Route::PromptStatus { chat_id, prompt_id } => prompt_status(runtime, &chat_id, &prompt_id),
        Route::Queue { chat_id } => queue(runtime, &chat_id),
        Route::ClearQueue { chat_id, origin } => clear_queue(runtime, &chat_id, origin),
    }
}

fn health(runtime: &Arc<Mutex<DesktopRuntime>>) -> Result<ApiResponse, ApiFailure> {
    let residents = lock(runtime)?
        .residents
        .list_residents()
        .map_err(store_failure)?
        .len();
    Ok(ApiResponse::ok(
        serde_json::to_value(HealthResponse {
            ok: true,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            residents: u32::try_from(residents).unwrap_or(u32::MAX),
        })
        .map_err(serialization_failure)?,
    ))
}

fn list_residents(runtime: &Arc<Mutex<DesktopRuntime>>) -> Result<ApiResponse, ApiFailure> {
    let core = lock(runtime)?;
    let mut residents = Vec::new();
    for record in core.residents.list_residents().map_err(store_failure)? {
        let queue = core
            .residents
            .queue_snapshot(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(store_failure)?;
        let sources = core
            .residents
            .list_sources(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(store_failure)?;
        residents.push(ResidentSummary {
            id: record.chat_id.clone(),
            title: record.title.clone(),
            state: enum_name(record.state),
            pause_reason: record.pause_reason.map(enum_name),
            queue_depth: queue.pending_count,
            next_wake_at: next_due(&sources),
        });
    }
    drop(core);
    Ok(ApiResponse::ok(
        serde_json::to_value(ResidentListResponse { residents }).map_err(serialization_failure)?,
    ))
}

fn create_prompt(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    body: Option<&[u8]>,
) -> Result<ApiResponse, ApiFailure> {
    let body = body.ok_or_else(|| ApiFailure::bad_request("a JSON request body is required"))?;
    let request: CreatePromptRequest = serde_json::from_slice(body).map_err(|error| {
        ApiFailure::bad_request(format!("the request body is invalid: {error}"))
    })?;
    if request.prompt.trim().is_empty() {
        return Err(ApiFailure::bad_request("prompt must not be empty"));
    }
    let group_key = match request.group_key.as_deref() {
        Some(key) => Some(namespaced_group_key(key)?),
        None => None,
    };
    let metadata = match request.metadata {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => Some(Value::Object(object)),
        Some(_) => return Err(ApiFailure::bad_request("metadata must be a JSON object")),
    };
    if let Some(key) = request.idempotency_key.as_deref() {
        if key.is_empty() || key.len() > MAX_IDEMPOTENCY_KEY_BYTES || key.contains('\0') {
            return Err(ApiFailure::bad_request(format!(
                "idempotencyKey must be 1-{MAX_IDEMPOTENCY_KEY_BYTES} bytes without NUL"
            )));
        }
    }
    if let Some(url) = request.callback_url.as_deref() {
        validate_callback_url(url)?;
    }

    // One clock read for the identity and the row: the store never reads it.
    let created_at = now_epoch_ms();
    let (prompt_id, item_id) = identities(chat_id, &request.prompt, created_at);
    let item = NewQueueItem {
        item_id: item_id.clone(),
        chat_id: chat_id.to_owned(),
        branch_id: RESIDENT_BRANCH_ID.to_owned(),
        source_id: None,
        origin: QueueOrigin::Api,
        group_key: group_key.clone(),
        prompt: request.prompt,
        payload: match metadata {
            Some(metadata) => json!({ "kind": "api", "metadata": metadata }),
            None => json!({ "kind": "api" }),
        },
        prompt_id: Some(prompt_id.clone()),
        idempotency_key: request.idempotency_key.clone(),
        callback_url: request.callback_url.clone(),
        created_at_epoch_ms: created_at,
    };

    // The state check and the admission share one lock, so a pause or a claim
    // can never slip between them.
    let outcome = {
        let core = lock(runtime)?;
        let record = core
            .residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .map_err(store_failure)?
            .ok_or_else(|| ApiFailure::not_found(format!("Resident '{chat_id}' does not exist")))?;
        if matches!(
            record.state,
            ResidentState::Paused | ResidentState::Completed | ResidentState::Superseded
        ) {
            return Err(ApiFailure {
                status: 409,
                code: "not_accepting",
                message: format!(
                    "Resident '{chat_id}' is {} and accepts no new prompts",
                    enum_name(record.state)
                ),
                state: Some(enum_name(record.state)),
            });
        }
        core.residents.admit(&item).map_err(admit_failure)?
    };

    if !outcome.duplicate {
        record_accepted(
            runtime,
            &item,
            &outcome.superseded_item_ids,
            group_key.as_deref(),
        );
        retain_results(runtime, chat_id);
    }
    let queue_depth = pending_depth(runtime, chat_id)?;
    Ok(ApiResponse::accepted(
        serde_json::to_value(super::model::PromptAcceptedResponse {
            prompt_id: outcome
                .item
                .prompt_id
                .clone()
                .unwrap_or_else(|| outcome.item.item_id.clone()),
            status: status_name(&outcome.item),
            queue_depth,
            duplicate: outcome.duplicate,
        })
        .map_err(serialization_failure)?,
    ))
}

fn prompt_status(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    prompt_id: &str,
) -> Result<ApiResponse, ApiFailure> {
    let found = lock(runtime)?
        .residents
        .get_prompt(chat_id, prompt_id)
        .map_err(store_failure)?
        .ok_or_else(|| ApiFailure::not_found(format!("prompt '{prompt_id}' does not exist")))?;
    Ok(ApiResponse::ok(
        serde_json::to_value(PromptStatusResponse::from_item(&found))
            .map_err(serialization_failure)?,
    ))
}

fn queue(runtime: &Arc<Mutex<DesktopRuntime>>, chat_id: &str) -> Result<ApiResponse, ApiFailure> {
    let core = lock(runtime)?;
    let resident_exists = core
        .residents
        .load_resident(chat_id, RESIDENT_BRANCH_ID)
        .map_err(store_failure)?
        .is_some();
    if !resident_exists {
        return Err(ApiFailure::not_found(format!(
            "Resident '{chat_id}' does not exist"
        )));
    }
    let snapshot = core
        .residents
        .queue_snapshot(chat_id, RESIDENT_BRANCH_ID)
        .map_err(store_failure)?;
    drop(core);
    Ok(ApiResponse::ok(
        serde_json::to_value(QueueResponse {
            depth: snapshot.pending_count,
            running: snapshot.running.as_ref().map(QueueEntry::from_item),
            items: snapshot.pending.iter().map(QueueEntry::from_item).collect(),
        })
        .map_err(serialization_failure)?,
    ))
}

fn clear_queue(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    origin: Option<QueueOrigin>,
) -> Result<ApiResponse, ApiFailure> {
    let dropped = {
        let core = lock(runtime)?;
        let resident_exists = core
            .residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .map_err(store_failure)?
            .is_some();
        if !resident_exists {
            return Err(ApiFailure::not_found(format!(
                "Resident '{chat_id}' does not exist"
            )));
        }
        // Only pending rows are affected; a running pass is never touched.
        core.residents
            .clear_pending(chat_id, RESIDENT_BRANCH_ID, origin, now_epoch_ms())
            .map_err(store_failure)?
    };
    let fact = (
        "chat.resident-queue-cleared",
        json!({
            "residentId": chat_id,
            "origin": origin.map(|origin| origin_name_of(origin)),
            "dropped": dropped,
            "cause": "api",
            "createdAt": now_label(),
        }),
    );
    let command_id = format!(
        "resident.api-clear.{}",
        &digest_bytes(
            format!(
                "aworkit-resident-api-clear-v1:{chat_id}:{}:{dropped}",
                now_epoch_ms()
            )
            .as_bytes()
        )[..40]
    );
    if let Err(error) = pass::append_facts(runtime, chat_id, &command_id, vec![fact]) {
        eprintln!("aworkit: could not record an API queue clear: {error}");
    }
    Ok(ApiResponse::ok(
        serde_json::to_value(QueueClearedResponse { dropped }).map_err(serialization_failure)?,
    ))
}

/// Records `chat.resident-trigger-accepted` for one API admission.
///
/// The queue row is already durable, so a lost audit append is reported and
/// never turns an accepted prompt into a refusal.
fn record_accepted(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    item: &NewQueueItem,
    superseded_item_ids: &[String],
    group_key: Option<&str>,
) {
    let fact_chat_id = item.chat_id.clone();
    let fact = (
        "chat.resident-trigger-accepted",
        json!({
            "residentId": item.chat_id,
            "itemId": item.item_id,
            "promptId": item.prompt_id,
            "origin": "api",
            "groupKey": group_key,
            "coalescedItemIds": superseded_item_ids,
            "createdAt": now_label(),
        }),
    );
    if let Err(error) = pass::append_facts(
        runtime,
        &fact_chat_id,
        &format!("resident.api.{}", item.item_id),
        vec![fact],
    ) {
        eprintln!("aworkit: could not record an accepted API trigger: {error}");
    }
}

/// Applies the result-retention rule after one admission.
fn retain_results(runtime: &Arc<Mutex<DesktopRuntime>>, chat_id: &str) {
    let result = (|| {
        let core = lock(runtime)?;
        core.residents
            .prune_terminal(
                chat_id,
                RESIDENT_BRANCH_ID,
                RETAINED_TERMINAL_PROMPTS,
                TERMINAL_RETENTION_MS,
                now_epoch_ms(),
            )
            .map_err(store_failure)
    })();
    if let Err(error) = result {
        eprintln!(
            "aworkit: could not prune retained Resident results: {}",
            error.message
        );
    }
}

/// The current pending depth of one Resident.
fn pending_depth(runtime: &Arc<Mutex<DesktopRuntime>>, chat_id: &str) -> Result<u32, ApiFailure> {
    Ok(lock(runtime)?
        .residents
        .queue_snapshot(chat_id, RESIDENT_BRANCH_ID)
        .map_err(store_failure)?
        .pending_count)
}

fn next_due(sources: &[ResidentSource]) -> Option<i64> {
    sources
        .iter()
        .filter(|source| source.enabled)
        .filter_map(|source| source.next_due_at_epoch_ms)
        .min()
}

/// Refuses a callback URL that this build could never deliver to.
///
/// The store accepts any `http://` or `https://` URL in its column, but the v1
/// delivery path is a plain HTTP/1.1 POST with no TLS stack. Accepting an
/// `https://` URL would leave the caller waiting for a report that can never
/// arrive, so the scheme is refused here at admission with the limitation named.
fn validate_callback_url(url: &str) -> Result<(), ApiFailure> {
    if url.is_empty() || url.len() > MAX_CALLBACK_URL_BYTES || url.contains('\0') {
        return Err(ApiFailure::bad_request(format!(
            "callbackUrl must be 1-{MAX_CALLBACK_URL_BYTES} bytes without NUL"
        )));
    }
    if let Some(rest) = url.strip_prefix("http://") {
        if rest.is_empty() {
            return Err(ApiFailure::bad_request(
                "callbackUrl must name a host, for example http://127.0.0.1:9000/done",
            ));
        }
        return Ok(());
    }
    if url.starts_with("https://") {
        return Err(ApiFailure::bad_request(
            "callbackUrl must be an http:// URL: https:// callback delivery is not supported in v1",
        ));
    }
    Err(ApiFailure::bad_request(
        "callbackUrl must be an http:// URL: https:// and other schemes are not supported in v1",
    ))
}

/// Builds the namespaced group key the store requires.
fn namespaced_group_key(key: &str) -> Result<String, ApiFailure> {
    if key.is_empty() || key.len() > MAX_GROUP_KEY_BYTES || key.contains('\0') {
        return Err(ApiFailure::bad_request(format!(
            "groupKey must be 1-{MAX_GROUP_KEY_BYTES} bytes without NUL"
        )));
    }
    Ok(format!("api:{key}"))
}

/// A stable prompt identity and the queue identity derived from it.
///
/// Both are opaque tokens of the store's identifier shape. The seed carries a
/// process-wide admission counter, so two identical prompts posted in the same
/// millisecond still get distinct identities — the store enforces uniqueness and
/// would otherwise refuse the second one as a duplicate `prompt_id`. A caller
/// that wants one prompt must use `idempotencyKey`.
fn identities(chat_id: &str, prompt: &str, created_at: i64) -> (String, String) {
    static ADMISSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let admission = ADMISSIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let seed = format!(
        "aworkit-resident-api-v1:{chat_id}:{created_at}:{}:{admission}:{prompt}",
        std::process::id()
    );
    let digest = digest_bytes(seed.as_bytes());
    let prompt_id = format!("prompt.{}", &digest[..24]);
    let item_id = format!("queue.{}", &digest[24..48]);
    (prompt_id, item_id)
}

fn origin_name_of(origin: QueueOrigin) -> String {
    serde_json::to_value(origin)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn enum_name<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn identifier(segment: &str) -> Result<String, ApiFailure> {
    if is_opaque_identifier(segment) {
        Ok(segment.to_owned())
    } else {
        Err(ApiFailure::bad_request(
            "an identifier is an opaque token: 1-128 ASCII letters, digits, '.', '_' or '-'",
        ))
    }
}

fn only(method: &Method, expected: Method) -> Result<(), ApiFailure> {
    if method == &expected {
        Ok(())
    } else {
        Err(ApiFailure::method_not_allowed())
    }
}

fn parse_origin(query: Option<&str>) -> Result<Option<QueueOrigin>, ApiFailure> {
    let Some(query) = query else {
        return Ok(None);
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != "origin" {
            continue;
        }
        return match value {
            "api" => Ok(Some(QueueOrigin::Api)),
            "interval" => Ok(Some(QueueOrigin::Interval)),
            "watch" => Ok(Some(QueueOrigin::Watch)),
            _ => Err(ApiFailure::bad_request(
                "origin must be api, interval or watch",
            )),
        };
    }
    Ok(None)
}

fn lock(
    runtime: &Arc<Mutex<DesktopRuntime>>,
) -> Result<std::sync::MutexGuard<'_, DesktopRuntime>, ApiFailure> {
    runtime
        .lock()
        .map_err(|_| internal_failure("the desktop runtime is unavailable"))
}

/// A store refusal, reported without any host path or SQL detail.
fn store_failure(error: aworkit_local_store::StoreError) -> ApiFailure {
    eprintln!("aworkit: Resident API store call failed: {error}");
    internal_failure("the Resident store could not complete the request")
}

fn serialization_failure(error: serde_json::Error) -> ApiFailure {
    eprintln!("aworkit: Resident API response could not be serialized: {error}");
    internal_failure("the response could not be built")
}

fn internal_failure(message: &str) -> ApiFailure {
    ApiFailure::internal(message)
}

/// Maps one admission refusal to its HTTP answer.
fn admit_failure(error: AdmitError) -> ApiFailure {
    match error {
        AdmitError::QueueFull { limit } => ApiFailure::new(
            429,
            "queue_full",
            format!("the Resident queue is full at {limit} pending prompts"),
        ),
        AdmitError::PromptTooLarge { limit_bytes } => ApiFailure::new(
            413,
            "prompt_too_large",
            format!("prompt must be at most {limit_bytes} bytes"),
        ),
        AdmitError::InvalidValue { field, reason } => {
            ApiFailure::bad_request(format!("{field}: {reason}"))
        }
        AdmitError::Store(aworkit_local_store::StoreError::ResidentNotFound { .. }) => {
            ApiFailure::not_found("Resident does not exist")
        }
        AdmitError::Store(error) => store_failure(error),
    }
}

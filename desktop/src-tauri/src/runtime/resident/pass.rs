//! One Resident pass: the synthesized command, its dispatch and its settlement.
//!
//! The pass is an ordinary workflow turn. It is executed only through
//! [`dispatch_chat_command`], which owns the Chat command lease, the frozen
//! authority, the pipeline and the cancellation registration. Nothing here
//! re-implements a workflow executor or writes a second history.

use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use aworkit_local_store::{
    PauseReason, QueueItem, QueueStatus, ResidentRecord, ResidentState, now_epoch_ms,
};
use aworkit_protocol::StableId;
use serde_json::{Value, json};

use super::super::concurrency::dispatch_chat_command;
use super::super::digest::canonical_hash;
use super::super::dto::{UiCommandInput, UiCommandReceipt};
use super::super::history::now_label;
use super::super::service::DesktopRuntime;
use super::outcome::{FailureKind, PassOutcome, PassResult, classify_dispatch_error, settle_pass};
use super::types::RESIDENT_BRANCH_ID;

/// How many times a dispatch may re-read the head before a version conflict is
/// reported as a failure. A conflict writes nothing, so re-dispatching the same
/// command ID is the same pass, never a replay of an effect.
const HEAD_CONFLICT_ATTEMPTS: usize = 4;
/// How many times an audit append may follow a concurrently advanced head.
const APPEND_ATTEMPTS: usize = 6;

/// Prefix of the synthesized command ID for one queued item.
///
/// The specification writes `resident:<itemId>`; `StableId` (and the Resident
/// store's identifier rule) admit only letters, digits, `.`, `_` and `-`, so
/// the separator is `.`.
const PASS_COMMAND_PREFIX: &str = "resident.";

/// Runs one claimed item to settlement on the calling thread.
///
/// The caller is a dedicated pass thread and holds no runtime lock. The queue
/// item is already `running` and the Resident already `running`; `claim_next`
/// made both transitions.
pub(super) fn run(runtime: Arc<Mutex<DesktopRuntime>>, record: ResidentRecord, item: QueueItem) {
    let chat_id = record.chat_id.clone();
    let item_id = item.item_id.clone();
    let binding = match runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())
        .and_then(|core| core.cancellation_controller.bind_pass(&chat_id, &item_id))
    {
        Ok(binding) => binding,
        Err(error) => {
            settle_unstarted(&runtime, &chat_id, &item, FailureKind::Other, &error);
            return;
        }
    };

    let (head_before, dispatch_result) = dispatch(runtime.clone(), &record, &item);
    let (outcome, range) = match dispatch_result {
        Ok(_) => read_pass(&runtime, &chat_id, head_before).unwrap_or_else(|error| {
            (
                PassOutcome::Failed {
                    error,
                    kind: FailureKind::Other,
                },
                None,
            )
        }),
        Err(error) if super::commands::is_pass_refusal(&error) => {
            // A Pause or Stop all landed between the claim and this point, so
            // the pass never entered the command path. That is a cancellation,
            // not a failure: the Resident already carries the pause the user
            // asked for, and failing the item would pause it again with a
            // different reason. The refused pass committed nothing of its own,
            // so it owns no sequence range either.
            (PassOutcome::Cancelled { result: None }, None)
        }
        Err(error) => {
            let range = read_pass_range(&runtime, &chat_id, head_before);
            (
                PassOutcome::Failed {
                    kind: classify_dispatch_error(&error),
                    error,
                },
                range,
            )
        }
    };
    if let Err(error) = settle(runtime.clone(), &record, &item, outcome, range) {
        eprintln!("aworkit: could not settle Resident pass '{item_id}': {error}");
    }
    drop(binding);
    // Whatever this pass left unclaimed was aimed at it. It must not cancel the
    // next pass of the same Resident.
    if let Ok(core) = runtime.lock() {
        core.cancellation_controller.clear_pending_stops(&chat_id);
    }
}

/// Synthesizes the canonical command for one queued item.
///
/// The first pass of a Resident stream is a `start`, which requires the stored
/// workflow and accepts the stored project; every later pass is an `enqueue`
/// against the frozen context. The payload is the command contract the Chat
/// composer uses (`input`), not a second vocabulary.
pub(super) fn synthesize_command(
    record: &ResidentRecord,
    item: &QueueItem,
    conversation_is_empty: bool,
    expected_version: u64,
) -> UiCommandInput {
    // A Telegram photo rides on the queue row exactly like a pasted picture:
    // the chat command path already accepts this array and the provider
    // adapters already know how to send it.
    let attachments = item
        .payload
        .get("attachments")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let mut payload = json!({"input": item.prompt, "attachments": attachments});
    if conversation_is_empty {
        payload["workflowId"] = Value::String(record.workflow_id.clone());
        if let Some(project_id) = &record.project_id {
            payload["projectId"] = Value::String(project_id.clone());
        }
    }
    UiCommandInput {
        schema_version: 1,
        command_id: pass_command_id(&item.item_id),
        expected_version,
        action: if conversation_is_empty {
            "start".into()
        } else {
            "enqueue".into()
        },
        target_id: Some(record.chat_id.clone()),
        payload,
    }
}

/// The durable command identity of one queued item.
fn pass_command_id(item_id: &str) -> String {
    let candidate = format!("{PASS_COMMAND_PREFIX}{item_id}");
    if StableId::parse(candidate.clone()).is_ok() {
        return candidate;
    }
    let digest = super::super::digest::digest_bytes(candidate.as_bytes());
    format!("{PASS_COMMAND_PREFIX}{}", &digest[..32])
}

/// Whether a command identity belongs to a synthesized trigger pass.
///
/// The prefix is the pass namespace: the supervisor builds every pass command
/// here, and the pre-dispatch gate authorizes exactly this namespace against the
/// Resident's `running` state. Anything else that drives a Resident — the
/// composer, a caller's explicit target — carries its own identity and is gated
/// as manual input instead.
pub(super) fn is_pass_command(command_id: &str) -> bool {
    command_id.starts_with(PASS_COMMAND_PREFIX)
}

/// The distinct identity of the pass-boundary audit append.
fn settle_command_id(item_id: &str) -> String {
    let candidate = format!("resident.settle.{item_id}");
    if StableId::parse(candidate.clone()).is_ok() {
        return candidate;
    }
    let digest = super::super::digest::digest_bytes(candidate.as_bytes());
    format!("resident.settle.{}", &digest[..32])
}

/// Dispatches the synthesized command, following a head that advanced between
/// the claim and the command's own fence.
fn dispatch(
    runtime: Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
) -> (u64, Result<UiCommandReceipt, String>) {
    let mut last = None;
    for attempt in 0..HEAD_CONFLICT_ATTEMPTS {
        let command = match build_command(&runtime, record, item) {
            Ok(command) => command,
            Err(error) => return (0, Err(error)),
        };
        let fence = command.expected_version;
        match dispatch_chat_command(runtime.clone(), command) {
            Ok(receipt) => return (fence, Ok(receipt)),
            Err(error) => {
                let retryable = error.starts_with("desktop version conflict");
                last = Some((fence, Err(error)));
                if !retryable || attempt + 1 == HEAD_CONFLICT_ATTEMPTS {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    last.expect("at least one dispatch attempt")
}

/// Reads the head and conversation under a short-lived runtime lock.
fn build_command(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
) -> Result<UiCommandInput, String> {
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    let history = core.history.for_chat(&record.chat_id)?;
    let conversation_is_empty = history.conversation()?.is_empty();
    Ok(synthesize_command(
        record,
        item,
        conversation_is_empty,
        history.head()?,
    ))
}

/// Reads what the pass committed and the sequence range it owns.
fn read_pass(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    head_before: u64,
) -> Result<(PassOutcome, Option<(u64, u64)>), String> {
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    let history = core.history.for_chat(chat_id)?;
    let head_after = history.head()?;
    if head_after <= head_before {
        return Ok((
            PassOutcome::Failed {
                error: "the pass committed no evidence".into(),
                kind: FailureKind::Other,
            },
            None,
        ));
    }
    let identity = StableId::parse(chat_id.to_owned()).map_err(|error| error.to_string())?;
    let events = history.events_for_chat(&identity)?;
    let range = Some((head_before + 1, head_after));
    Ok((settle_pass(&events, head_before + 1, head_after), range))
}

/// The sequence range a failed dispatch committed, when it committed any.
fn read_pass_range(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    head_before: u64,
) -> Option<(u64, u64)> {
    read_pass(runtime, chat_id, head_before)
        .ok()
        .and_then(|(_, range)| range)
}

/// Applies one pass outcome to the queue item, the Resident and the stream.
fn settle(
    runtime: Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
    outcome: PassOutcome,
    range: Option<(u64, u64)>,
) -> Result<(), String> {
    let chat_id = record.chat_id.clone();
    let now = now_epoch_ms();
    let finished_at = now_label();
    match outcome {
        PassOutcome::Completed { result } => {
            settle_store(
                &runtime,
                &chat_id,
                item,
                QueueStatus::Completed,
                result.as_ref(),
                range,
                None,
            )?;
            append_facts(
                &runtime,
                &chat_id,
                &settle_command_id(&item.item_id),
                vec![pass_finished_fact(
                    record,
                    item,
                    "completed",
                    result.as_ref(),
                    range,
                    None,
                    &finished_at,
                )],
            )?;
            post_result(&runtime, record, item, result.as_ref());
            Ok(())
        }
        PassOutcome::CompletedAndResidentDone { result } => {
            settle_store(
                &runtime,
                &chat_id,
                item,
                QueueStatus::Completed,
                result.as_ref(),
                range,
                None,
            )?;
            let completed = {
                let core = runtime
                    .lock()
                    .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
                // Entering the terminal state drops the pending queue and
                // disables the sources in the same store transaction. A Run
                // that a Restart already superseded keeps that state: the old
                // pass settles its queue row but can never resurrect the Run.
                core.residents
                    .set_resident_state(
                        &chat_id,
                        RESIDENT_BRANCH_ID,
                        ResidentState::Completed,
                        None,
                        None,
                        now,
                    )
                    .map_err(|error| error.to_string())?
            };
            let mut facts = vec![pass_finished_fact(
                record,
                item,
                "completed",
                result.as_ref(),
                range,
                None,
                &finished_at,
            )];
            if completed.state == ResidentState::Completed {
                facts.push((
                    "chat.resident-completed",
                    json!({
                        "residentId": chat_id,
                        "itemId": item.item_id,
                        "reason": "completion",
                        "createdAt": finished_at,
                    }),
                ));
            }
            append_facts(&runtime, &chat_id, &settle_command_id(&item.item_id), facts)?;
            post_result(&runtime, record, item, result.as_ref());
            Ok(())
        }
        PassOutcome::Cancelled { result } => {
            settle_store(
                &runtime,
                &chat_id,
                item,
                QueueStatus::Cancelled,
                result.as_ref(),
                range,
                None,
            )?;
            append_facts(
                &runtime,
                &chat_id,
                &settle_command_id(&item.item_id),
                vec![pass_finished_fact(
                    record,
                    item,
                    "cancelled",
                    result.as_ref(),
                    range,
                    None,
                    &finished_at,
                )],
            )
            .map(|_| ())
        }
        PassOutcome::Failed { error, kind } => {
            finish_failed(&runtime, record, item, &error, kind, &finished_at, now)
        }
    }
}

/// Writes the terminal queue row and the Resident's pass bookkeeping.
/// Posts a settled answer to Telegram, if this Resident has a bot.
///
/// Best effort: a delivery failure must never turn a settled pass into a
/// failed one, so it is reported and the pass keeps its outcome.
fn post_result(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
    result: Option<&PassResult>,
) {
    let Some(result) = result else {
        return;
    };
    let Ok(mut core) = runtime.lock() else {
        return;
    };
    if let Err(error) =
        super::super::telegram::deliver_pass_result(&mut core, record, item, &result.text)
    {
        eprintln!("aworkit: could not queue the Telegram reply: {error}");
    }
}

fn settle_store(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    item: &QueueItem,
    status: QueueStatus,
    result: Option<&PassResult>,
    sequences: Option<(u64, u64)>,
    error: Option<&str>,
) -> Result<(), String> {
    let now = now_epoch_ms();
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    core.residents
        .finish_item(
            &item.item_id,
            status,
            result.map(|result| result.text.as_str()),
            sequences,
            error,
            now,
        )
        .map_err(|error| error.to_string())?;
    core.residents
        .record_pass_finished(chat_id, RESIDENT_BRANCH_ID, now, Some(status_name(status)))
        .map_err(|error| error.to_string())?;
    // A completed or cancelled pass is not a provider failure, so the
    // consecutive-failure streak starts over (spec §9).
    if status != QueueStatus::Failed {
        core.residents
            .bump_provider_failure_streak(chat_id, RESIDENT_BRANCH_ID, true, now)
            .map_err(|error| error.to_string())?;
    }
    // Result retention is applied where a result is produced (specification
    // §7): the settled row this pass just wrote is now part of the retained
    // window, and older rows beyond it are removed.
    super::sources::prune_results(&core.residents, chat_id);
    Ok(())
}

/// Fails the item, then applies the dispatch policy for its class.
fn finish_failed(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
    error: &str,
    kind: FailureKind,
    finished_at: &str,
    now: i64,
) -> Result<(), String> {
    let chat_id = record.chat_id.clone();
    {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        core.residents
            .finish_item(
                &item.item_id,
                QueueStatus::Failed,
                None,
                None,
                Some(error),
                now,
            )
            .map_err(|error| error.to_string())?;
        core.residents
            .record_pass_finished(&chat_id, RESIDENT_BRANCH_ID, now, Some("failed"))
            .map_err(|error| error.to_string())?;
    }
    let mut facts = vec![pass_finished_fact(
        record,
        item,
        "failed",
        None,
        None,
        Some(error),
        finished_at,
    )];
    let mut paused_for_telegram = false;
    if let Some((reason, detail)) = failure_pause(runtime, &chat_id, kind, error)? {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        let paused = core
            .residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(reason),
                Some(&detail),
                now_epoch_ms(),
            )
            .map_err(|error| error.to_string())?;
        // A superseded Run stays terminal; its failure is history, not a pause.
        if paused.state == ResidentState::Paused {
            paused_for_telegram = true;
            facts.push((
                "chat.resident-state-changed",
                json!({
                    "residentId": paused.chat_id,
                    "state": "paused",
                    "reason": pause_name(reason),
                    "detail": paused.pause_detail,
                    "cause": "pass_failed",
                    "passCancelled": false,
                    "createdAt": finished_at,
                }),
            ));
        }
    }
    if let Ok(mut core) = runtime.lock() {
        if let Err(error) = super::super::telegram::deliver_pass_failure(
            &mut core,
            record,
            item,
            error,
            paused_for_telegram,
        ) {
            eprintln!("aworkit: could not queue the Telegram failure notice: {error}");
        }
    }
    append_facts(runtime, &chat_id, &settle_command_id(&item.item_id), facts).map(|_| ())
}

/// Decides whether a failed class pauses dispatch.
///
/// Configuration cannot resolve, so no model could act on it. A provider
/// failure pauses only when the Resident's consecutive-failure bound is
/// reached; the bound is counted at this boundary and never inside the pass.
fn failure_pause(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    kind: FailureKind,
    error: &str,
) -> Result<Option<(PauseReason, String)>, String> {
    match kind {
        FailureKind::Configuration => Ok(Some((
            PauseReason::Configuration,
            format!("the pass could not start because its configuration is invalid: {error}"),
        ))),
        FailureKind::Provider => {
            let (streak, limit) = {
                let core = runtime
                    .lock()
                    .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
                let record = core
                    .residents
                    .load_resident(chat_id, RESIDENT_BRANCH_ID)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("Resident '{chat_id}' disappeared"))?;
                (
                    core.residents
                        .bump_provider_failure_streak(
                            chat_id,
                            RESIDENT_BRANCH_ID,
                            false,
                            now_epoch_ms(),
                        )
                        .map_err(|error| error.to_string())?,
                    record.provider_retry_limit,
                )
            };
            Ok((streak >= limit).then(|| {
                (
                    PauseReason::ProviderFailure,
                    format!(
                        "the provider failed {streak} consecutive passes (limit {limit}): {error}"
                    ),
                )
            }))
        }
        FailureKind::Other => Ok(None),
    }
}

/// Settles a pass that could not even be bound for cancellation.
fn settle_unstarted(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    item: &QueueItem,
    kind: FailureKind,
    error: &str,
) {
    let now = now_epoch_ms();
    let finished_at = now_label();
    let result = (|| {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        core.residents
            .finish_item(
                &item.item_id,
                QueueStatus::Failed,
                None,
                None,
                Some(error),
                now,
            )
            .map_err(|error| error.to_string())?;
        core.residents
            .record_pass_finished(chat_id, RESIDENT_BRANCH_ID, now, Some("failed"))
            .map_err(|error| error.to_string())?;
        Ok::<(), String>(())
    })();
    if let Err(settle_error) = result {
        eprintln!("aworkit: could not settle unstarted Resident pass: {settle_error}");
        return;
    }
    let mut facts = vec![(
        "chat.resident-pass-finished",
        json!({
            "residentId": chat_id,
            "itemId": item.item_id,
            "origin": origin_name(item),
            "sourceId": item.source_id,
            "status": "failed",
            "hasResult": false,
            "error": error,
            "createdAt": finished_at,
        }),
    )];
    if kind == FailureKind::Configuration
        && let Ok(core) = runtime.lock()
        && let Ok(paused) = core.residents.set_resident_state(
            chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Paused,
            Some(PauseReason::Configuration),
            Some(error),
            now,
        )
        && paused.state == ResidentState::Paused
    {
        facts.push((
            "chat.resident-state-changed",
            json!({
                "residentId": chat_id,
                "state": "paused",
                "reason": "configuration",
                "detail": error,
                "cause": "pass_failed",
                "passCancelled": false,
                "createdAt": finished_at,
            }),
        ));
    }
    if let Err(append_error) =
        append_facts(runtime, chat_id, &settle_command_id(&item.item_id), facts)
    {
        eprintln!("aworkit: could not record the unstarted Resident pass: {append_error}");
    }
}

/// Settles a pass whose thread the operating system refused to start.
///
/// The item was already claimed, so leaving it `running` would strand the
/// Resident until the next application start. The item fails with the spawn
/// error and the Resident pauses with `dependency`, because the OS refusing a
/// thread is exactly the kind of condition no model can act on.
pub(super) fn settle_spawn_failure(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    record: &ResidentRecord,
    item: &QueueItem,
    error: &str,
) {
    let now = now_epoch_ms();
    let finished_at = now_label();
    let chat_id = record.chat_id.clone();
    let detail = format!("a Resident pass could not start: {error}");
    let store = (|| -> Result<bool, String> {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        core.residents
            .finish_item(
                &item.item_id,
                QueueStatus::Failed,
                None,
                None,
                Some(error),
                now,
            )
            .map_err(|error| error.to_string())?;
        core.residents
            .record_pass_finished(&chat_id, RESIDENT_BRANCH_ID, now, Some("failed"))
            .map_err(|error| error.to_string())?;
        let paused = core
            .residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(PauseReason::Dependency),
                Some(&detail),
                now,
            )
            .map_err(|error| error.to_string())?;
        Ok(paused.state == ResidentState::Paused)
    })();
    let paused = match store {
        Ok(paused) => paused,
        Err(store_error) => {
            eprintln!("aworkit: could not settle an unstarted Resident pass: {store_error}");
            return;
        }
    };
    let mut facts = vec![pass_finished_fact(
        record,
        item,
        "failed",
        None,
        None,
        Some(error),
        &finished_at,
    )];
    if paused {
        facts.push((
            "chat.resident-state-changed",
            json!({
                "residentId": chat_id,
                "state": "paused",
                "reason": "dependency",
                "detail": detail,
                "cause": "pass_spawn_failed",
                "passCancelled": false,
                "createdAt": finished_at,
            }),
        ));
    }
    if let Err(append_error) =
        append_facts(runtime, &chat_id, &settle_command_id(&item.item_id), facts)
    {
        eprintln!("aworkit: could not record the unstarted Resident pass: {append_error}");
    }
}

/// One `chat.resident-pass-finished` payload.
fn pass_finished_fact(
    record: &ResidentRecord,
    item: &QueueItem,
    status: &str,
    result: Option<&PassResult>,
    sequences: Option<(u64, u64)>,
    error: Option<&str>,
    finished_at: &str,
) -> (&'static str, Value) {
    (
        "chat.resident-pass-finished",
        json!({
            "residentId": record.chat_id,
            "itemId": item.item_id,
            "origin": origin_name(item),
            "sourceId": item.source_id,
            "status": status,
            "resultSequenceStart": sequences.map(|(start, _)| start),
            "resultSequenceEnd": sequences.map(|(_, end)| end),
            "hasResult": result.is_some(),
            "resultTruncated": result.is_some_and(|result| result.truncated),
            "error": error,
            "createdAt": finished_at,
        }),
    )
}

/// Appends Supervisor audit facts, following a head advanced by other work.
///
/// The command identity belongs to the caller and is distinct from the pass
/// command's own deduplication key, so settlement never reuses the pass's
/// receipt identity.
pub(super) fn append_facts(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    chat_id: &str,
    command_id: &str,
    facts: Vec<(&'static str, Value)>,
) -> Result<UiCommandReceipt, String> {
    let fingerprint = canonical_hash(&json!({"commandId": command_id, "facts": &facts}))?;
    let mut last = None;
    for attempt in 0..APPEND_ATTEMPTS {
        let attempt_result = (|| {
            let core = runtime
                .lock()
                .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
            let history = core.history.for_chat(chat_id)?;
            let head = history.head()?;
            history.append(&command_id, &fingerprint, head, facts.clone())
        })();
        match attempt_result {
            Ok(receipt) => return Ok(receipt),
            Err(error) => {
                let retryable = error.starts_with("desktop version conflict");
                last = Some(error);
                if !retryable || attempt + 1 == APPEND_ATTEMPTS {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Err(last.expect("at least one append attempt"))
}

fn status_name(status: QueueStatus) -> &'static str {
    match status {
        QueueStatus::Completed => "completed",
        QueueStatus::Failed => "failed",
        QueueStatus::Cancelled => "cancelled",
        QueueStatus::Pending => "pending",
        QueueStatus::Running => "running",
        QueueStatus::Superseded => "superseded",
        QueueStatus::Dropped => "dropped",
    }
}

fn pause_name(reason: PauseReason) -> &'static str {
    match reason {
        PauseReason::User => "user",
        PauseReason::ProviderFailure => "provider_failure",
        PauseReason::Configuration => "configuration",
        PauseReason::Budget => "budget",
        PauseReason::Dependency => "dependency",
        PauseReason::Interrupted => "interrupted",
    }
}

fn origin_name(item: &QueueItem) -> &'static str {
    match item.origin {
        aworkit_local_store::QueueOrigin::Interval => "interval",
        aworkit_local_store::QueueOrigin::Watch => "watch",
        aworkit_local_store::QueueOrigin::Api => "api",
        aworkit_local_store::QueueOrigin::Manual => "manual",
        aworkit_local_store::QueueOrigin::Telegram => "telegram",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aworkit_local_store::{CreateResidentRequest, QueueOrigin, QueueStatus};
    use aworkit_trusted_core::MemoryCredentialStore;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn record() -> ResidentRecord {
        ResidentRecord {
            chat_id: "chat.resident".into(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            title: "Nightly triage".into(),
            workflow_id: "workflow.simple-chat".into(),
            project_id: Some("project.files".into()),
            state: ResidentState::Idle,
            pause_reason: None,
            pause_detail: None,
            provider_failure_streak: 0,
            daily_budget_micros: None,
            provider_retry_limit: 10,
            created_at_epoch_ms: 1,
            updated_at_epoch_ms: 1,
            last_pass_started_at_epoch_ms: None,
            last_pass_finished_at_epoch_ms: None,
            last_pass_outcome: None,
            usage_cursor_sequence: 0,
            budget_warning_day: None,
            unpriced_usage: false,
            prompt: None,
            telegram_credential_ref: None,
            telegram_bot_username: None,
            telegram_chat_id: None,
            telegram_paired_user_id: None,
            telegram_enabled: false,
        }
    }

    fn item() -> QueueItem {
        QueueItem {
            item_id: "queue.1".into(),
            chat_id: "chat.resident".into(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            source_id: Some("source.interval".into()),
            origin: QueueOrigin::Interval,
            group_key: None,
            prompt: "Triage the overnight queue.".into(),
            payload: json!({}),
            status: QueueStatus::Running,
            superseded_by: None,
            prompt_id: None,
            idempotency_key: None,
            callback_url: None,
            created_at_epoch_ms: 1,
            started_at_epoch_ms: Some(2),
            finished_at_epoch_ms: None,
            result_text: None,
            result_sequence_start: None,
            result_sequence_end: None,
            error: None,
        }
    }

    #[test]
    fn the_first_pass_starts_with_the_stored_workflow_and_project() {
        let command = synthesize_command(&record(), &item(), true, 7);
        assert_eq!(command.action, "start");
        assert_eq!(command.command_id, "resident.queue.1");
        assert_eq!(command.target_id.as_deref(), Some("chat.resident"));
        assert_eq!(command.expected_version, 7);
        assert_eq!(command.payload["workflowId"], "workflow.simple-chat");
        assert_eq!(command.payload["projectId"], "project.files");
        assert_eq!(command.payload["input"], "Triage the overnight queue.");
    }

    #[test]
    fn a_later_pass_enqueues_without_repeating_the_first_start_fields() {
        let command = synthesize_command(&record(), &item(), false, 42);
        assert_eq!(command.action, "enqueue");
        assert_eq!(command.expected_version, 42);
        assert!(command.payload.get("workflowId").is_none());
        assert!(command.payload.get("projectId").is_none());
        assert_eq!(command.payload["input"], "Triage the overnight queue.");
    }

    #[test]
    fn a_command_identity_that_would_exceed_the_protocol_is_digested() {
        let long = "a".repeat(128);
        let command_id = pass_command_id(&long);
        assert!(StableId::parse(command_id.clone()).is_ok(), "{command_id}");
        assert_eq!(command_id.len(), "resident.".len() + 32);
    }

    fn resident_with_retry_limit(limit: u32) -> (TempDir, Arc<Mutex<DesktopRuntime>>, String) {
        let root = TempDir::new().expect("temporary profile");
        let runtime = DesktopRuntime::open_with_credential_store(
            root.path(),
            Arc::new(MemoryCredentialStore::default()),
        )
        .expect("desktop runtime");
        let chat_id = "chat.resident.policy".to_owned();
        runtime
            .residents
            .create_resident(&CreateResidentRequest {
                chat_id: chat_id.clone(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                title: "Nightly triage".into(),
                workflow_id: "workflow.simple-chat".into(),
                project_id: None,
                daily_budget_micros: None,
                provider_retry_limit: limit,
                prompt: None,
                created_at_epoch_ms: 1,
            })
            .expect("resident row");
        (root, Arc::new(Mutex::new(runtime)), chat_id)
    }

    #[test]
    fn a_configuration_failure_pauses_dispatch_immediately() {
        let (_root, runtime, chat_id) = resident_with_retry_limit(10);
        let pause = failure_pause(
            &runtime,
            &chat_id,
            FailureKind::Configuration,
            "workflow 'workflow.gone' does not exist in the workflow library",
        )
        .expect("policy")
        .expect("configuration pauses at once");
        assert_eq!(pause.0, PauseReason::Configuration);
        assert!(pause.1.contains("does not exist"), "{}", pause.1);
    }

    #[test]
    fn a_provider_failure_pauses_only_at_the_resident_bound() {
        let (_root, runtime, chat_id) = resident_with_retry_limit(2);
        let first = failure_pause(
            &runtime,
            &chat_id,
            FailureKind::Provider,
            "the provider connection timed out",
        )
        .expect("policy");
        assert!(first.is_none(), "one failed pass stays below the bound");
        let second = failure_pause(
            &runtime,
            &chat_id,
            FailureKind::Provider,
            "the provider connection timed out",
        )
        .expect("policy")
        .expect("the bound pauses dispatch");
        assert_eq!(second.0, PauseReason::ProviderFailure);
        assert!(second.1.contains("2 consecutive"), "{}", second.1);
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(record.provider_failure_streak, 2);
    }

    #[test]
    fn an_unattributed_failure_does_not_pause_dispatch() {
        let (_root, runtime, chat_id) = resident_with_retry_limit(1);
        assert!(
            failure_pause(&runtime, &chat_id, FailureKind::Other, "version conflict")
                .expect("policy")
                .is_none()
        );
    }
}

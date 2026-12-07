//! Resident commands routed from the desktop Chat command surface.
//!
//! Every mutating action validates that its target is a Resident, writes the
//! operational fact through [`ResidentStore`] and appends the matching audit
//! event to the same canonical Chat stream. None of these actions run a pass,
//! freeze a workflow or touch an ordinary Chat.

use aworkit_local_store::{
    AdmitError, CreateResidentRequest, NewQueueItem, PauseReason, QueueOrigin, ResidentRecord,
    ResidentSource, ResidentSourceIdMapping, ResidentSourceKind, ResidentState,
    ResidentTelegramSettings, RestartResidentRequest, StoreError, now_epoch_ms,
};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::super::dto::{UiCommandInput, UiCommandReceipt};
use super::super::history::{ChatHistory, identity_for_seed};
use super::super::history_index::ChatSummaryProjection;
use super::super::service::DesktopRuntime;
use super::capabilities::reject_approval_nodes;
use super::types::{NewResidentRequestDto, RESIDENT_BRANCH_ID, ResidentSourceInputDto};

/// Default bound on consecutive provider-failure passes (spec §9).
const DEFAULT_PROVIDER_RETRY_LIMIT: u32 = 10;

/// The prefix every pre-dispatch authorization refusal carries.
///
/// The supervisor claims a queue item while its Resident is `idle` and only
/// then spawns the pass thread, which waits for the Chat command lease before
/// it can enter the command path. A Pause or Stop all inside that window
/// changes the durable state, so the claimed pass is no longer authorized. The
/// refusal is an error string (the dispatch boundary carries nothing else), so
/// the prefix is the contract between the gate here and the pass settlement in
/// [`super::pass`]: a refusal settles the item `cancelled` and never pauses the
/// Resident a second time.
pub(super) const PASS_REFUSAL_PREFIX: &str = "Resident pass refused";

/// Whether a dispatch error is the pre-dispatch authorization refusal.
pub(super) fn is_pass_refusal(error: &str) -> bool {
    error.starts_with(PASS_REFUSAL_PREFIX)
}

/// One validated Resident target.
struct ResidentTarget {
    chat_id: String,
    record: ResidentRecord,
    history: ChatHistory,
}

/// Routes one action to its Resident handler.
pub(crate) fn dispatch(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    match input.action.as_str() {
        "new_resident" => new_resident(runtime, input, fingerprint),
        "resident_pause" => pause(runtime, input, fingerprint),
        "resident_resume" => resume(runtime, input, fingerprint),
        "resident_stop_pass" => stop_pass(runtime, input, fingerprint),
        "resident_stop_all" => stop_all(runtime, input, fingerprint),
        "resident_clear_queue" => clear_queue(runtime, input, fingerprint),
        "resident_run_now" => run_now(runtime, input, fingerprint),
        "resident_source_upsert" => source_upsert(runtime, input, fingerprint),
        "resident_source_delete" => source_delete(runtime, input, fingerprint),
        "resident_settings_update" => settings_update(runtime, input, fingerprint),
        "resident_telegram_update" => telegram_update(runtime, input, fingerprint),
        "resident_restart" => restart(runtime, input, fingerprint),
        other => Err(format!(
            "desktop resident action '{other}' is not implemented"
        )),
    }
}

/// Creates the Chat stream, Resident row, initial sources and their audit facts.
///
/// The order is deliberate: the store row first, the Chat stream facts second,
/// the navigation index last. A failure after the stream commit leaves a
/// Resident that the sidebar does not show but that the same command ID can
/// finish creating; the stream itself is never reusable as a New Chat draft.
fn new_resident(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    if let Some(receipt) = runtime
        .history
        .replay_navigation(&input.command_id, fingerprint)?
    {
        return Ok(receipt);
    }
    let request: NewResidentRequestDto = serde_json::from_value(input.payload.clone())
        .map_err(|error| format!("new_resident payload is invalid: {error}"))?;
    let workflow_id = request.workflow_id.trim().to_owned();
    if workflow_id.is_empty() {
        return Err("new_resident requires a workflowId".into());
    }
    let snapshot = runtime.documents.workflow_snapshot_for(&workflow_id);
    if snapshot.document.is_null() {
        return Err(format!(
            "workflow '{workflow_id}' does not exist in the workflow library"
        ));
    }
    runtime
        .documents
        .require_executable_workflow(&workflow_id)
        .map_err(|error| format!("workflow '{workflow_id}' is not executable: {error}"))?;
    reject_approval_nodes(&workflow_id, &snapshot.document)?;
    let project_id = request
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let project_name = match &project_id {
        Some(project_id) => {
            let settings = runtime.documents.settings();
            let project = settings
                .projects
                .iter()
                .find(|project| project.id == *project_id)
                .ok_or_else(|| format!("project '{project_id}' is not saved"))?;
            Some(project.name.clone())
        }
        None => None,
    };
    let daily_budget_micros = request
        .daily_budget_usd_per_day
        .map(usd_to_micros)
        .transpose()?;
    let provider_retry_limit = request
        .provider_retry_limit
        .unwrap_or(DEFAULT_PROVIDER_RETRY_LIMIT);
    let title = request.title.trim().to_owned();
    if title.is_empty() {
        return Err("new_resident requires a non-empty title".into());
    }

    let identity = identity_for_seed(&input.command_id)?;
    let chat_id = identity.chat_id.to_string();
    let created = runtime.residents.create_resident(&CreateResidentRequest {
        chat_id: chat_id.clone(),
        branch_id: RESIDENT_BRANCH_ID.into(),
        title: title.clone(),
        workflow_id: workflow_id.clone(),
        project_id: project_id.clone(),
        daily_budget_micros,
        provider_retry_limit,
        prompt: request.prompt.clone(),
        created_at_epoch_ms: now_epoch_ms(),
    });
    let record = match created {
        Ok(record) => record,
        // The same command ID may be finishing a creation that already wrote
        // the row. Its identity is derived from that ID, so it is the same
        // Resident and the remaining facts are the same facts.
        Err(StoreError::ResidentAlreadyExists { .. }) => runtime
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Resident '{chat_id}' exists but cannot be read"))?,
        Err(error) => return Err(error.to_string()),
    };
    let created_at = record.created_at_epoch_ms.to_string();

    let mut facts = vec![(
        "chat.resident-created",
        json!({
            "residentId": record.chat_id,
            "runId": identity.run_id,
            "title": record.title,
            "workflowId": record.workflow_id,
            "projectId": record.project_id,
            "state": enum_name(record.state),
            "dailyBudgetMicros": record.daily_budget_micros,
            "providerRetryLimit": record.provider_retry_limit,
            "createdAt": created_at,
        }),
    )];
    for (index, source_input) in request.sources.iter().enumerate() {
        let source = create_source(runtime, &record, source_input, &input.command_id, index)?;
        // A new api source is a new reason to own the API port, so it clears a
        // bind latch left by a previous conflict.
        if source.kind == ResidentSourceKind::Api {
            runtime.http.clear_bind_block();
        }
        facts.push((
            "chat.resident-source-changed",
            source_payload(&record, &source, false, &created_at),
        ));
    }

    // The Chat identity is known before the navigation index exists, so the
    // stream commit binds it explicitly instead of reading the current
    // selection. A retried command returns the first receipt.
    let history = runtime.history.for_identity(identity.clone());
    let receipt = match history.replay(&input.command_id, fingerprint)? {
        Some(receipt) => receipt,
        None => history.append(&input.command_id, fingerprint, 0, facts)?,
    };
    let summary = ChatSummaryProjection {
        head_sequence: receipt.current_version,
        title,
        project_id,
        project_name,
        phase: "draft".into(),
        updated_at: created_at,
    };
    runtime
        .history
        .create_resident_chat(&input.command_id, fingerprint, &identity, summary)?;
    Ok(receipt)
}

/// Restarts a Resident into a fresh Chat/Run and keeps the old one as history.
///
/// The new identity and every new source identity are derived from the command
/// ID, so a retried command addresses exactly the Run the first attempt would
/// have created. The current configuration is validated first, so a broken
/// workflow or a deleted project refuses the Restart without cancelling or
/// superseding anything. A live pass is then signalled through the ordinary Stop
/// controller: it settles against the old stream while the new Run starts with
/// no conversation, no queue and the current workflow binding.
///
/// The deduplication ledger is database-global, so one UI command writes under
/// three derived identities: the old stream's facts, the new stream's facts and
/// the navigation entry. The navigation receipt is returned because selecting
/// the new Chat is the visible outcome of a Restart.
fn restart(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    let navigation_command_id = restart_navigation_command_id(&input.command_id);
    if let Some(receipt) = runtime
        .history
        .replay_navigation(&navigation_command_id, fingerprint)?
    {
        return Ok(receipt);
    }
    let identity = identity_for_seed(&input.command_id)?;
    let new_chat_id = identity.chat_id.to_string();
    if target.record.state == ResidentState::Superseded {
        // A previous attempt may have committed the store transaction and then
        // failed before every fact or the sidebar row. Its new Run is derived
        // from this same command ID, so finishing it is idempotent.
        if let Some(existing) = runtime
            .residents
            .load_resident(&new_chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
        {
            let sources = runtime
                .residents
                .list_sources(&new_chat_id, RESIDENT_BRANCH_ID)
                .map_err(|error| error.to_string())?;
            return finish_restart(
                runtime,
                &input,
                fingerprint,
                &target,
                &identity,
                existing,
                sources,
                false,
            );
        }
        return Err(superseded_refusal(runtime, &target.record, "Restart"));
    }

    // A Restart ends the old Run permanently, so it must not be the moment a
    // broken workflow or project is discovered. The same checks `new_resident`
    // performs run first, before the live pass is signalled and before the store
    // transaction: a refusal changes nothing the user can still run.
    validate_restart_target(runtime, &target.record)?;

    // A pass that is already in flight is stopped exactly like Stop does: the
    // durable row proves a supervisor pass, the command registry proves a manual
    // one. The restart continues immediately; the old pass settles against the
    // old stream and cannot move the superseded row again.
    let active_command = runtime
        .chat_commands()
        .active_ids()
        .iter()
        .any(|chat_id| chat_id == &target.chat_id);
    let cancelled = if target.record.state == ResidentState::Running || active_command {
        signal_stop(runtime, &target.record, &input.command_id, active_command)?
    } else {
        false
    };

    let old_sources = runtime
        .residents
        .list_sources(&target.chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?;
    let source_ids = old_sources
        .iter()
        .map(|source| ResidentSourceIdMapping {
            old_source_id: source.source_id.clone(),
            new_source_id: restart_source_id(&input.command_id, &source.source_id),
        })
        .collect();
    let outcome = runtime
        .residents
        .restart_resident(&RestartResidentRequest {
            old_chat_id: target.chat_id.clone(),
            old_branch_id: RESIDENT_BRANCH_ID.into(),
            new_chat_id: new_chat_id.clone(),
            new_branch_id: RESIDENT_BRANCH_ID.into(),
            source_ids,
            local_day: local_day(),
            at_epoch_ms: now_epoch_ms(),
        })
        .map_err(|error| error.to_string())?;
    finish_restart(
        runtime,
        &input,
        fingerprint,
        &target,
        &identity,
        outcome.resident,
        outcome.sources,
        cancelled,
    )
}

/// Refuses a Restart whose stored configuration could no longer run a pass.
///
/// The checks are the ones [`new_resident`] applies before a Resident exists,
/// repeated here because the workflow and the project can change after it does.
/// A workflow that is missing, not executable or gated by an approval node, and
/// a project that is no longer saved, all refuse. The message names the broken
/// thing and what to do, and no mutation has happened yet: the old Run keeps its
/// state, its sources and its queue, so the user can fix the configuration and
/// restart again.
fn validate_restart_target(
    runtime: &DesktopRuntime,
    record: &ResidentRecord,
) -> Result<(), String> {
    let workflow_id = record.workflow_id.as_str();
    let snapshot = runtime.documents.workflow_snapshot_for(workflow_id);
    if snapshot.document.is_null() {
        return Err(format!(
            "workflow '{workflow_id}' no longer exists in the workflow library; fix it or choose another workflow before restarting Resident '{}'",
            record.title
        ));
    }
    runtime
        .documents
        .require_executable_workflow(workflow_id)
        .map_err(|error| {
            format!(
                "workflow '{workflow_id}' is not executable: {error}; fix it before restarting Resident '{}'",
                record.title
            )
        })?;
    reject_approval_nodes(workflow_id, &snapshot.document).map_err(|error| {
        format!(
            "{error}; remove it before restarting Resident '{}'",
            record.title
        )
    })?;
    if let Some(project_id) = record.project_id.as_deref() {
        let settings = runtime.documents.settings();
        if !settings
            .projects
            .iter()
            .any(|project| project.id == project_id)
        {
            return Err(format!(
                "project '{project_id}' is not saved; recreate it or choose another project before restarting Resident '{}'",
                record.title
            ));
        }
    }
    Ok(())
}

/// Appends both streams' Restart facts and the new sidebar row.
///
/// Every append is replay-guarded, so this is also the completion path for a
/// retry whose store transaction committed earlier. The old stream records the
/// terminal transition and the link to its successor; the new stream records a
/// creation exactly like [`new_resident`] plus one source fact per copy.
#[allow(clippy::too_many_arguments)]
fn finish_restart(
    runtime: &mut DesktopRuntime,
    input: &UiCommandInput,
    fingerprint: &str,
    target: &ResidentTarget,
    identity: &super::super::history::ChatIdentityV1,
    new_record: ResidentRecord,
    sources: Vec<ResidentSource>,
    cancelled: bool,
) -> Result<UiCommandReceipt, String> {
    let created_at = new_record.created_at_epoch_ms.to_string();
    let at = new_record.created_at_epoch_ms;
    append_once(
        &target.history,
        &restart_old_command_id(&input.command_id),
        fingerprint,
        vec![
            (
                "chat.resident-state-changed",
                json!({
                    "residentId": target.chat_id,
                    "state": "superseded",
                    "reason": null,
                    "detail": null,
                    "cause": "restart",
                    "passCancelled": cancelled,
                    "createdAt": super::super::history::now_label(),
                }),
            ),
            (
                "chat.resident-restarted",
                json!({
                    "residentId": target.chat_id,
                    "newChatId": new_record.chat_id,
                    "at": at,
                    "createdAt": super::super::history::now_label(),
                }),
            ),
        ],
    )?;

    let mut facts = vec![(
        "chat.resident-created",
        json!({
            "residentId": new_record.chat_id,
            "runId": identity.run_id,
            "title": new_record.title,
            "workflowId": new_record.workflow_id,
            "projectId": new_record.project_id,
            "state": enum_name(new_record.state),
            "dailyBudgetMicros": new_record.daily_budget_micros,
            "providerRetryLimit": new_record.provider_retry_limit,
            "createdAt": created_at,
        }),
    )];
    for source in &sources {
        facts.push((
            "chat.resident-source-changed",
            source_payload(&new_record, source, false, &created_at),
        ));
    }
    let new_history = runtime.history.for_identity(identity.clone());
    let new_receipt = append_once(
        &new_history,
        &restart_new_command_id(&input.command_id),
        fingerprint,
        facts,
    )?;

    let summary = ChatSummaryProjection {
        head_sequence: new_receipt.current_version,
        title: new_record.title.clone(),
        project_id: new_record.project_id.clone(),
        project_name: project_name(runtime, new_record.project_id.as_deref()),
        phase: "draft".into(),
        updated_at: created_at,
    };
    runtime.history.create_resident_chat(
        &restart_navigation_command_id(&input.command_id),
        fingerprint,
        identity,
        summary,
    )
}

/// The Chat a new Resident's project names in the sidebar, when it still exists.
fn project_name(runtime: &DesktopRuntime, project_id: Option<&str>) -> Option<String> {
    let project_id = project_id?;
    runtime
        .documents
        .settings()
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .map(|project| project.name.clone())
}

/// Appends facts once, retrying a head conflict with a fresh read.
///
/// The old Run may still be settling its cancelled pass, so its head can move
/// between the read and the append. A conflict writes nothing; replaying the
/// derived command identity afterwards returns the first receipt.
fn append_once(
    history: &ChatHistory,
    command_id: &str,
    fingerprint: &str,
    facts: Vec<(&str, Value)>,
) -> Result<UiCommandReceipt, String> {
    for _ in 0..6 {
        if let Some(receipt) = history.replay(command_id, fingerprint)? {
            return Ok(receipt);
        }
        let head = history.head()?;
        match history.append(command_id, fingerprint, head, facts.clone()) {
            Ok(receipt) => return Ok(receipt),
            Err(error) if error.contains("head conflict") => continue,
            Err(error) => return Err(error),
        }
    }
    Err("the Resident stream kept advancing while its Restart facts were appended".into())
}

/// Per-stream command identity of the old Run's Restart facts.
fn restart_old_command_id(command_id: &str) -> String {
    format!(
        "resident.restart-old.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-restart-old-v1:{command_id}").as_bytes()
        )[..40]
    )
}

/// Per-stream command identity of the new Run's creation facts.
fn restart_new_command_id(command_id: &str) -> String {
    format!(
        "resident.restart-new.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-restart-new-v1:{command_id}").as_bytes()
        )[..40]
    )
}

/// Per-stream command identity of the sidebar row that selects the new Run.
fn restart_navigation_command_id(command_id: &str) -> String {
    format!(
        "resident.restart-nav.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-restart-nav-v1:{command_id}").as_bytes()
        )[..40]
    )
}

/// The stable new identity of one copied source.
///
/// The command ID makes the mapping reproducible for a retried command, and the
/// old source ID keeps every copy distinct inside one restart.
fn restart_source_id(command_id: &str, old_source_id: &str) -> String {
    format!(
        "source.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-restart-source-v1:{command_id}:{old_source_id}").as_bytes()
        )[..24]
    )
}

/// Refuses an action on a Run that a Restart replaced.
fn refuse_superseded(
    runtime: &DesktopRuntime,
    record: &ResidentRecord,
    action: &str,
) -> Result<(), String> {
    if record.state == ResidentState::Superseded {
        return Err(superseded_refusal(runtime, record, action));
    }
    Ok(())
}

/// The refusal text of a superseded Run, naming its successor when recorded.
fn superseded_refusal(runtime: &DesktopRuntime, record: &ResidentRecord, action: &str) -> String {
    let successor = runtime
        .history
        .for_chat(&record.chat_id)
        .ok()
        .and_then(|history| history.resident_restart_target().ok().flatten());
    match successor {
        Some(new_chat_id) => format!(
            "Resident '{}' was already restarted as Run '{new_chat_id}'; a superseded Run accepts no {action}",
            record.title
        ),
        None => format!(
            "Resident '{}' was already restarted; a superseded Run accepts no {action}",
            record.title
        ),
    }
}

/// Pauses dispatch with reason `user`; an in-flight pass is not cancelled.
fn pause(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "pause")?;
    if target.record.state == ResidentState::Completed {
        return Err(format!(
            "Resident '{}' is completed and cannot be paused",
            target.record.title
        ));
    }
    if target.record.state == ResidentState::Paused
        && target.record.pause_reason == Some(PauseReason::User)
        && target.record.pause_detail.is_none()
    {
        return Ok(acknowledged(&input, target.history.head()?));
    }
    let record = runtime
        .residents
        .set_resident_state(
            &target.chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Paused,
            Some(PauseReason::User),
            None,
            now_epoch_ms(),
        )
        .map_err(|error| error.to_string())?;
    // A paused Resident accepts no trigger, so its watchers stop now instead of
    // on the next supervisor tick: nothing should keep observing a folder for
    // work the Resident will not run. Resume re-arms them through the same
    // state-driven reconciliation (see `resume` below).
    runtime.watchers.stop_resident(&target.chat_id);
    append_state(
        &target.history,
        &input,
        fingerprint,
        &record,
        "pause",
        false,
    )
}

/// Resumes dispatch. A budget pause stays suspended until the ceiling clears.
fn resume(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "resume")?;
    if target.record.state != ResidentState::Paused {
        return Err(format!(
            "Resident '{}' is {} and cannot be resumed; only a paused Resident can resume",
            target.record.title,
            enum_name(target.record.state)
        ));
    }
    if target.record.pause_reason == Some(PauseReason::Budget) && {
        // Price anything committed since the last tick first: a Resume can
        // arrive before the supervisor's next tick, and its decision must
        // use the real accrued total rather than a lagging row.
        if let Err(error) = super::budget::accrue_with_settings(runtime, &target.record) {
            eprintln!("aworkit: could not accrue Resident usage before a Resume: {error}");
        }
        super::budget::resume_blocked(&runtime.residents, &target.record)?
    } {
        return Err(
            "the daily budget is still exhausted; raise the budget or wait for the local day to roll over"
                .into(),
        );
    }
    resume_to_idle(
        runtime,
        &target.history,
        &input.command_id,
        fingerprint,
        &target.record,
        "resume",
        None,
    )
    // Watchers need no call here: the supervisor reconciles desired and running
    // watchers on every tick, so the row becoming `idle` re-arms every enabled
    // watch source on the next tick — including one that paused the Resident
    // with `dependency`, which is exactly the "a later Resume may re-arm it"
    // rule. A root that is still missing pauses again instead of spinning.
}

/// The one paused -> idle transition: durable state, schedule repair, audit.
///
/// Shared by the explicit Resume command and the manual-input gate, so a pause
/// is always lifted exactly one way and always leaves the same facts behind.
/// `lifted_reason` names the pause this transition ends; the manual path passes
/// `user` so its audit fact records which pause the message lifted, while a
/// Resume keeps reporting only the idle state it produced.
fn resume_to_idle(
    runtime: &mut DesktopRuntime,
    history: &ChatHistory,
    command_id: &str,
    fingerprint: &str,
    record: &ResidentRecord,
    cause: &str,
    lifted_reason: Option<&str>,
) -> Result<UiCommandReceipt, String> {
    let now = now_epoch_ms();
    let resumed = runtime
        .residents
        .set_resident_state(
            &record.chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Idle,
            None,
            None,
            now,
        )
        .map_err(|error| error.to_string())?;
    // A pause suspends evaluation without touching the cursor, so resuming
    // re-arms every interval source from now: the boundaries that passed while
    // dispatch was suspended must never become a catch-up burst (spec §5).
    // Re-arming is a schedule repair, not part of the state transition, so a
    // failure is reported instead of leaving the resume without its audit fact.
    if let Err(error) =
        super::sources::rearm_interval_sources(&runtime.residents, &record.chat_id, now)
    {
        eprintln!("aworkit: could not re-arm Resident interval sources: {error}");
    }
    // A Resume is a user action, so it retries a listener whose bind failed and
    // was latched: the next tick tries the port once more.
    runtime.http.clear_bind_block();
    let head = history.head()?;
    history.append(
        command_id,
        fingerprint,
        head,
        vec![(
            "chat.resident-state-changed",
            json!({
                "residentId": resumed.chat_id,
                "state": enum_name(resumed.state),
                "reason": lifted_reason,
                "detail": resumed.pause_detail,
                "cause": cause,
                "passCancelled": false,
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )
}

/// Cancels the Resident's running pass through the normal Stop controller.
fn stop_pass(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "stop")?;
    if target.record.state == ResidentState::Completed {
        return Err(format!(
            "Resident '{}' is completed and has no pass to stop",
            target.record.title
        ));
    }
    let cancelled = signal_stop(runtime, &target.record, &input.command_id, false)?;
    // A requested pause wins over the stop; otherwise Stop leaves the
    // Resident idle so the next trigger can be dispatched.
    let record = if target.record.state == ResidentState::Paused {
        target.record
    } else {
        runtime
            .residents
            .set_resident_state(
                &target.chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Idle,
                None,
                None,
                now_epoch_ms(),
            )
            .map_err(|error| error.to_string())?
    };
    append_state(
        &target.history,
        &input,
        fingerprint,
        &record,
        "stop_pass",
        cancelled,
    )
}

/// Signals cancellation for a Resident pass that is actually in flight.
///
/// Two independent facts prove a pass is live: the durable row is `running` (a
/// supervisor pass), or the Chat command registry holds an active command for
/// this Chat (`active_command`, which is how a manual composer pass appears —
/// it leaves the row `idle`). A Resident with neither owns no pass, so touching
/// the controller would leave an early "pending" marker that cancels the next
/// pass. When the row is `running`, the request names the running queue item, so
/// a marker left across the narrow window between claiming the item and
/// registering for cancellation belongs to that exact pass; if the row stopped
/// being running before the signal landed, the marker is resolved so it cannot
/// survive to cancel a later pass. A manual pass has no queue item, so its Stop
/// is untargeted and cancels the pass that registers next — this Chat's own
/// active command.
fn signal_stop(
    runtime: &DesktopRuntime,
    record: &ResidentRecord,
    command_id: &str,
    active_command: bool,
) -> Result<bool, String> {
    let running = record.state == ResidentState::Running;
    if !running && !active_command {
        return Ok(false);
    }
    let running_item = if running {
        runtime
            .residents
            .queue_snapshot(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
            .running
            .map(|item| item.item_id)
    } else {
        None
    };
    let active = match running_item.as_deref() {
        Some(item_id) => runtime.cancellation_controller.request_stop_for_pass(
            &record.chat_id,
            command_id,
            item_id,
        )?,
        None => runtime
            .cancellation_controller
            .request_stop(&record.chat_id, command_id)?,
    };
    if !active && !still_dispatching(runtime, record, running)? {
        runtime
            .cancellation_controller
            .discard_stop_request(&record.chat_id, command_id);
    }
    Ok(active)
}

/// Whether the pass a signal just missed may still register for cancellation.
///
/// A queued pass registers inside the pipeline; between the claim and that
/// registration the signal only queues a targeted marker. That marker is stale
/// — and must be removed — when the row has stopped being `running`, because
/// nothing is dispatching any more. A manual pass leaves the row `idle`, so its
/// liveness is the Chat command registry: while the Chat still owns an active
/// command the untargeted marker may still be consumed by it.
fn still_dispatching(
    runtime: &DesktopRuntime,
    record: &ResidentRecord,
    running: bool,
) -> Result<bool, String> {
    if running {
        let current = runtime
            .residents
            .load_resident(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Resident '{}' disappeared", record.chat_id))?;
        return Ok(current.state == ResidentState::Running);
    }
    Ok(runtime
        .chat_commands()
        .active_ids()
        .iter()
        .any(|chat_id| chat_id == &record.chat_id))
}

/// Cancels every in-flight Resident pass and pauses every Resident with reason
/// `user`. Allowed without a target; a completed Resident stays terminal.
///
/// A pass is in flight either because the durable row is `running` (a
/// supervisor pass) or because the Chat command registry holds an active command
/// for the Chat (a manual composer pass, which leaves the row `idle`). Both are
/// signalled through the same controller the ordinary Chat Stop uses, so Stop
/// all reaches manual work too. A Resident with neither is only paused: it has
/// no pass to cancel, and an early marker would cancel its next one.
fn stop_all(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let residents = runtime
        .residents
        .list_residents()
        .map_err(|error| error.to_string())?;
    // Read the registry once: every decision below sees the same set of live
    // commands, and the read takes no runtime lock of its own.
    let active_commands = runtime.chat_commands().active_ids();
    let mut version = 0;
    let mut changed = 0;
    for record in residents {
        if matches!(
            record.state,
            ResidentState::Completed | ResidentState::Paused | ResidentState::Superseded
        ) {
            continue;
        }
        let has_active_command = active_commands
            .iter()
            .any(|chat_id| chat_id == &record.chat_id);
        let cancelled = if record.state == ResidentState::Running || has_active_command {
            signal_stop(runtime, &record, &input.command_id, has_active_command)?
        } else {
            // No durable pass and no active command: an idle Resident is only
            // paused below, and any marker the host pre-signalled for a pass
            // that has since settled is resolved.
            runtime
                .cancellation_controller
                .discard_stop_request(&record.chat_id, &input.command_id);
            false
        };
        let paused = runtime
            .residents
            .set_resident_state(
                &record.chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(PauseReason::User),
                None,
                now_epoch_ms(),
            )
            .map_err(|error| error.to_string())?;
        // Stop-all pauses every Resident, so every watcher stops with it.
        runtime.watchers.stop_resident(&record.chat_id);
        let history = runtime.history.for_chat(&paused.chat_id)?;
        // One UI command spans many streams, and a deduplication key is
        // database-global. Each stream therefore gets its own derived command
        // ID; the receipt still reports the UI's command ID.
        let receipt = append_state_as(
            &history,
            &stop_all_command_id(&input.command_id, &paused.chat_id),
            fingerprint,
            &paused,
            "stop_all",
            cancelled,
        )?;
        version = version.max(receipt.current_version);
        changed += 1;
    }
    Ok(UiCommandReceipt {
        command_id: input.command_id,
        accepted: true,
        current_version: version,
        reason: (changed == 0).then(|| "No running Resident needed stopping.".into()),
        credential_mutation: None,
    })
}

/// Drops pending prompts; a running pass is never touched.
fn clear_queue(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    if !input.payload.is_object() && !input.payload.is_null() {
        return Err("resident_clear_queue requires an object payload".into());
    }
    let origin = match input.payload.get("origin") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_origin(value)?),
    };
    let dropped = runtime
        .residents
        .clear_pending(&target.chat_id, RESIDENT_BRANCH_ID, origin, now_epoch_ms())
        .map_err(|error| error.to_string())?;
    let receipt = append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-queue-cleared",
            json!({
                "residentId": target.chat_id,
                "origin": origin.map(enum_name),
                "dropped": dropped,
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )?;
    Ok(receipt)
}

/// Queues one immediate pass for a Resident (v2 §2).
///
/// Run now is a trigger, not a second dispatch path: it admits an ordinary
/// queue item with `origin = manual`, and the supervisor claims it on its next
/// tick exactly like a timer, a watcher or an API prompt. The budget ceiling,
/// the pause gate and coalescing therefore apply unchanged, and this command
/// never spawns a pass itself.
///
/// The target gate mirrors manual composer input (specification §8): a
/// completed Resident refuses, a pause the user did not ask for refuses with its
/// reason, and a user pause is lifted first - through the same transition an
/// explicit Resume performs - so the queued prompt can actually run.
fn run_now(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    // The payload is validated first: a malformed request must never lift a
    // pause as a side effect of being refused.
    let requested = requested_run_now_prompt(&input.payload)?;
    match target.record.state {
        ResidentState::Completed => {
            return Err(format!(
                "Resident '{}' is complete; a new Resident is required to run it again",
                target.record.title
            ));
        }
        ResidentState::Superseded => {
            return Err(superseded_refusal(runtime, &target.record, "Run now"));
        }
        ResidentState::Paused => {
            if target.record.pause_reason != Some(PauseReason::User) {
                return Err(paused_refusal(&target.record, "Run now"));
            }
            // The resume is its own fact under a derived command identity, so
            // this command's identity stays free for the accepted trigger.
            resume_to_idle(
                runtime,
                &target.history,
                &run_now_resume_command_id(&input.command_id),
                fingerprint,
                &target.record,
                "run_now",
                Some("user"),
            )?;
        }
        ResidentState::Idle | ResidentState::Running => {}
    }

    let now = now_epoch_ms();
    let prompt = run_now_prompt(&target.record, requested, now);
    let group_key = manual_group_key(&target.chat_id);
    let item_id = run_now_item_id(&target.chat_id, now, &input.command_id);
    let item = NewQueueItem {
        item_id: item_id.clone(),
        chat_id: target.chat_id.clone(),
        branch_id: RESIDENT_BRANCH_ID.into(),
        source_id: None,
        origin: QueueOrigin::Manual,
        group_key: Some(group_key.clone()),
        prompt,
        payload: json!({ "kind": "manual", "requestedAtEpochMs": now }),
        // A manual click names no prompt and no callback; only the HTTP route
        // does.
        prompt_id: None,
        idempotency_key: None,
        callback_url: None,
        created_at_epoch_ms: now,
    };
    let outcome = runtime
        .residents
        .admit(&item)
        .map_err(|error| match error {
            AdmitError::QueueFull { limit } => format!(
                "Resident '{}' queue is full at {limit} pending items; nothing was queued",
                target.record.title
            ),
            other => other.to_string(),
        })?;
    append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-trigger-accepted",
            json!({
                "residentId": target.chat_id,
                "itemId": item_id,
                "sourceId": null,
                "origin": "manual",
                "groupKey": group_key,
                "coalescedItemIds": outcome.superseded_item_ids,
                "requestedAtEpochMs": now,
                "missedIntervals": 0,
                "catchUp": false,
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )
}

/// The prompt a Run-now request carries, when it carries a usable one.
///
/// An absent, `null` or blank prompt is "no prompt supplied" rather than a
/// refusal: the caller asked for a run, not for an empty pass.
fn requested_run_now_prompt(payload: &Value) -> Result<Option<String>, String> {
    let value = match payload {
        Value::Null => return Ok(None),
        Value::Object(object) => match object.get("prompt") {
            None | Some(Value::Null) => return Ok(None),
            Some(value) => value,
        },
        _ => return Err("resident_run_now requires an object payload".into()),
    };
    let prompt = value
        .as_str()
        .ok_or_else(|| "resident_run_now prompt must be a string".to_owned())?
        .trim();
    Ok((!prompt.is_empty()).then(|| prompt.to_owned()))
}

/// The prompt a Run-now pass uses: the caller's own text, else the Resident's
/// standing prompt, else the deterministic default.
///
/// A Run now click is not a trigger source, so there is no source template to
/// consult: the standing prompt is exactly what the operator configured for a
/// wake-up that names no source. `{source}` and `{time}` render as they would
/// for a timer, and the rendered text takes the same 8 KiB bound.
fn run_now_prompt(record: &ResidentRecord, requested: Option<String>, now_epoch_ms: i64) -> String {
    if let Some(prompt) = requested {
        return prompt;
    }
    let at = super::sources::local_rfc3339(now_epoch_ms);
    super::sources::render_prompt(
        None,
        record.prompt.as_deref(),
        &record.title,
        Some(&at),
        None,
        || format!("Run now: {}.", record.title),
    )
}

/// The coalescing group of a Run-now prompt.
///
/// It carries the Chat id, so every click while a manual prompt is still pending
/// supersedes that prompt and one extra run happens instead of a stack of them.
fn manual_group_key(chat_id: &str) -> String {
    format!("manual:{chat_id}")
}

/// The durable queue identity of one Run-now admission.
///
/// The click time and the command identity are both in the digest, so two
/// clicks in the same millisecond are still two different rows.
fn run_now_item_id(chat_id: &str, requested_at_epoch_ms: i64, command_id: &str) -> String {
    let digest = super::super::digest::digest_bytes(
        format!("aworkit-resident-run-now-v1:{chat_id}:{requested_at_epoch_ms}:{command_id}")
            .as_bytes(),
    );
    format!("queue.{}", &digest[..24])
}

/// The audit identity of the resume one Run-now performs on a user pause.
fn run_now_resume_command_id(command_id: &str) -> String {
    format!(
        "resident.run-now.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-run-now-resume-v1:{command_id}").as_bytes()
        )[..40]
    )
}

/// Inserts or replaces one trigger source.
fn source_upsert(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "source edits")?;
    if target.record.state == ResidentState::Completed {
        return Err(format!(
            "Resident '{}' is completed and its sources are stopped",
            target.record.title
        ));
    }
    let source_input: ResidentSourceInputDto = serde_json::from_value(input.payload.clone())
        .map_err(|error| format!("resident_source_upsert payload is invalid: {error}"))?;
    let source = match source_input.source_id.as_deref() {
        Some(source_id) if !source_id.trim().is_empty() => {
            if !runtime
                .residents
                .list_sources(&target.chat_id, RESIDENT_BRANCH_ID)
                .map_err(|error| error.to_string())?
                .iter()
                .any(|source| source.source_id == source_id)
            {
                return Err(format!(
                    "Resident '{}' has no source '{source_id}'",
                    target.record.title
                ));
            }
            update_source(runtime, &target.record, &source_input, source_id)?
        }
        _ => create_source(runtime, &target.record, &source_input, &input.command_id, 0)?,
    };
    // Creating or editing an api source is a user action: retry a latched bind.
    if source.kind == ResidentSourceKind::Api {
        runtime.http.clear_bind_block();
    }
    append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-source-changed",
            source_payload(
                &target.record,
                &source,
                false,
                &super::super::history::now_label(),
            ),
        )],
    )
}

/// Deletes one trigger source owned by the targeted Resident.
fn source_delete(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "source edits")?;
    let source_id = input
        .payload
        .get("sourceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "resident_source_delete requires a sourceId".to_owned())?;
    let deleted_kind = runtime
        .residents
        .list_sources(&target.chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|source| source.source_id == source_id)
        .map(|source| source.kind)
        .ok_or_else(|| {
            format!(
                "Resident '{}' has no source '{source_id}'",
                target.record.title
            )
        })?;
    runtime
        .residents
        .delete_source(source_id)
        .map_err(|error| error.to_string())?;
    if deleted_kind == ResidentSourceKind::Api {
        runtime.http.clear_bind_block();
    }
    append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-source-changed",
            json!({
                "residentId": target.chat_id,
                "sourceId": source_id,
                "deleted": true,
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )
}

/// Updates the title, daily budget, provider retry limit and standing prompt.
///
/// Presence decides the intent: an omitted field keeps its stored value, an
/// explicit `null` clears the optional budget, and an explicit `null` or blank
/// prompt clears the standing prompt.
fn settings_update(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "settings edits")?;
    if target.record.state == ResidentState::Completed {
        return Err(format!(
            "Resident '{}' is completed and its settings are frozen",
            target.record.title
        ));
    }
    let payload = input
        .payload
        .as_object()
        .ok_or_else(|| "resident_settings_update requires an object payload".to_owned())?;
    let mut changed = Vec::new();
    let mut record = target.record.clone();
    if let Some(value) = payload.get("title") {
        let title = value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "resident_settings_update title must be a non-empty string".to_owned()
            })?;
        record = runtime
            .residents
            .set_resident_title(&target.chat_id, RESIDENT_BRANCH_ID, title, now_epoch_ms())
            .map_err(|error| error.to_string())?;
        runtime
            .history
            .update_resident_summary(&target.chat_id, title)?;
        changed.push("title");
    }
    let budget_key = payload.contains_key("dailyBudgetUsdPerDay");
    let retry_key = payload.contains_key("providerRetryLimit");
    let prompt_key = payload.contains_key("prompt");
    if budget_key || retry_key || prompt_key {
        let budget = match payload.get("dailyBudgetUsdPerDay") {
            None => record.daily_budget_micros,
            Some(Value::Null) => None,
            Some(value) => Some(usd_to_micros(value.as_f64().ok_or_else(|| {
                "dailyBudgetUsdPerDay must be a number or null".to_owned()
            })?)?),
        };
        let retry_limit = match payload.get("providerRetryLimit") {
            None => record.provider_retry_limit,
            Some(value) => u32::try_from(
                value
                    .as_u64()
                    .ok_or_else(|| "providerRetryLimit must be a positive integer".to_owned())?,
            )
            .map_err(|_| "providerRetryLimit must be a positive integer".to_owned())?,
        };
        // Presence decides the intent: an omitted prompt keeps the stored one,
        // an explicit null or blank text clears it. The store normalizes blank
        // text to "no prompt" and enforces the 8 KiB bound.
        let prompt = match payload.get("prompt") {
            None => record.prompt.clone(),
            Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err("resident_settings_update prompt must be a string or null".into());
            }
        };
        record = runtime
            .residents
            .update_resident_settings(
                &target.chat_id,
                RESIDENT_BRANCH_ID,
                budget,
                retry_limit,
                prompt.as_deref(),
                now_epoch_ms(),
            )
            .map_err(|error| error.to_string())?;
        if budget_key || retry_key {
            changed.push("budget");
        }
        if prompt_key {
            changed.push("prompt");
        }
    }
    if changed.is_empty() {
        return Err("resident_settings_update requires at least one setting".into());
    }
    append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-state-changed",
            json!({
                "residentId": target.chat_id,
                "state": enum_name(record.state),
                "reason": record.pause_reason.map(enum_name),
                "detail": record.pause_detail,
                "cause": "settings",
                "changed": changed,
                "dailyBudgetMicros": record.daily_budget_micros,
                "providerRetryLimit": record.provider_retry_limit,
                "prompt": record.prompt,
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )
}

/// Records the Resident's own Telegram bot and clears a stale pairing when the
/// bot identity itself changes.
fn telegram_update(
    runtime: &mut DesktopRuntime,
    input: UiCommandInput,
    fingerprint: &str,
) -> Result<UiCommandReceipt, String> {
    let target = resident_target(runtime, &input)?;
    if let Some(receipt) = target.history.replay(&input.command_id, fingerprint)? {
        return Ok(receipt);
    }
    refuse_superseded(runtime, &target.record, "Telegram settings")?;
    let payload = input
        .payload
        .as_object()
        .ok_or_else(|| "resident_telegram_update requires an object payload".to_owned())?;
    let telegram = payload
        .get("telegram")
        .and_then(Value::as_object)
        .ok_or_else(|| "resident_telegram_update requires a telegram object".to_owned())?;

    let enabled = telegram
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let credential_ref = match telegram.get("credentialRef") {
        None => target.record.telegram_credential_ref.clone(),
        Some(Value::Null) => None,
        Some(Value::String(reference)) if reference.trim().is_empty() => None,
        Some(Value::String(reference)) => Some(reference.trim().to_owned()),
        Some(_) => {
            return Err("telegram credentialRef must be a string or null".into());
        }
    };
    let bot_username = match telegram.get("botUsername") {
        None => target.record.telegram_bot_username.clone(),
        Some(Value::Null) => None,
        Some(Value::String(username)) if username.trim().is_empty() => None,
        Some(Value::String(username)) => Some(username.trim().to_owned()),
        Some(_) => {
            return Err("telegram botUsername must be a string or null".into());
        }
    };
    if enabled && credential_ref.is_none() {
        return Err("a Resident Telegram bot needs a verified bot token first".into());
    }

    // A different bot is a different conversation: the old chat must pair again.
    let bot_changed = credential_ref != target.record.telegram_credential_ref;
    let settings = ResidentTelegramSettings {
        telegram_credential_ref: credential_ref,
        telegram_bot_username: bot_username,
        telegram_chat_id: if bot_changed {
            None
        } else {
            target.record.telegram_chat_id.clone()
        },
        telegram_paired_user_id: if bot_changed {
            None
        } else {
            target.record.telegram_paired_user_id.clone()
        },
        telegram_enabled: enabled,
    };
    let record = runtime
        .residents
        .update_resident_telegram(
            &target.chat_id,
            RESIDENT_BRANCH_ID,
            &settings,
            now_epoch_ms(),
        )
        .map_err(|error| error.to_string())?;

    append_facts(
        &target.history,
        &input,
        fingerprint,
        vec![(
            "chat.resident-state-changed",
            json!({
                "residentId": target.chat_id,
                "state": enum_name(record.state),
                "reason": record.pause_reason.map(enum_name),
                "detail": record.pause_detail,
                "cause": "settings",
                "changed": ["telegram"],
                "telegramEnabled": record.telegram_enabled,
                "telegramPaired": record.telegram_chat_id.is_some(),
                "createdAt": super::super::history::now_label(),
            }),
        )],
    )
}

/// Binds a Resident's first `start` to the workflow and project on its row.
///
/// The supervisor's synthesized first pass already supplies both, but a manual
/// message before that pass is an ordinary `start` the composer built. The row
/// is the only authority: a payload that names a different workflow or project
/// is refused rather than coerced, because that difference is a choice the user
/// made and the Resident could never honour it. A payload that carries neither
/// is filled from the row, so the first pass freezes exactly what the Resident
/// was created with — including "no project", which must not inherit the
/// remembered Chat default.
///
/// Returns whether the target was a Resident. An ordinary Chat returns `false`
/// and keeps its remembered-default behaviour untouched.
pub(crate) fn bind_start_to_resident(
    runtime: &DesktopRuntime,
    input: &mut UiCommandInput,
) -> Result<bool, String> {
    let Some(chat_id) = input_target_chat(runtime, input)? else {
        return Ok(false);
    };
    let Some(record) = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    let workflow_name = runtime
        .documents
        .workflow_snapshot_for(&record.workflow_id)
        .document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&record.workflow_id)
        .to_owned();
    let object = input
        .payload
        .as_object_mut()
        .ok_or_else(|| "a start command payload must be an object".to_owned())?;
    if let Some(requested) = carried_id(object.get("workflowId"))
        && requested != record.workflow_id
    {
        return Err(format!(
            "Resident '{}' is bound to workflow '{workflow_name}' ({}); refusing to start it with workflow '{requested}'",
            record.title, record.workflow_id
        ));
    }
    if let Some(requested) = carried_id(object.get("projectId"))
        && Some(requested.as_str()) != record.project_id.as_deref()
    {
        return Err(format!(
            "Resident '{}' is bound to workflow '{workflow_name}' ({}) and project '{}'; refusing to start it with project '{requested}'",
            record.title,
            record.workflow_id,
            record.project_id.as_deref().unwrap_or("none")
        ));
    }
    object.insert(
        "workflowId".into(),
        Value::String(record.workflow_id.clone()),
    );
    object.insert(
        "projectId".into(),
        record.project_id.clone().map_or(Value::Null, Value::String),
    );
    Ok(true)
}

/// Enforces the Resident dispatch gate on manual composer input and on a
/// synthesized trigger pass.
///
/// A Resident is dispatched by its supervisor only while it is idle, and the
/// composer must not be a way around that rule (spec §3, §8). Both reach a
/// Resident through the ordinary Chat command path, so the gate is decided here,
/// before `prepare_workflow_context` can freeze a pass.
///
/// - A synthesized pass (`resident.` namespace) is authorized only while its
///   Resident is `running`, which is the transition the supervisor's own claim
///   made. The claim happens before the pass thread waits for the Chat command
///   lease and before it registers for cancellation, so a Pause or Stop all in
///   that window leaves a claimed item that must not start. It is refused here
///   and settled `cancelled` by the pass driver, never paused again.
/// - `completed` is terminal: a manual message is refused, naming the Resident.
/// - a pause the user did not ask for is a decision they must make explicitly,
///   so typing never resumes budget, provider-failure, configuration,
///   dependency or interrupted; the refusal carries the reason and its detail.
/// - a *user* pause is the one pause the composer may lift. The transition is
///   the same one `resident_resume` performs - durable state, schedule repair
///   and audit fact - and it is appended before this command stages its pass,
///   under a derived command identity so the manual command's own identity
///   stays unconsumed.
///
/// Returns the new stream head when it resumed the Resident: that append is the
/// command's own write, so the pass's fence advances with it. An ordinary Chat
/// and an idle or running Resident are untouched.
pub(crate) fn gate_manual_input(
    runtime: &mut DesktopRuntime,
    input: &UiCommandInput,
    fingerprint: &str,
) -> Result<Option<u64>, String> {
    let is_pass = super::pass::is_pass_command(&input.command_id);
    let Some(chat_id) = input_target_chat(runtime, input)? else {
        return Ok(None);
    };
    let Some(record) = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if is_pass {
        // The claim set `running` before this command existed. Anything else
        // means a Pause, Stop pass or Stop all landed in the dispatch window.
        // A pass that already entered the command path never reaches this gate
        // again, so a pause after dispatch still does not abort it.
        return match record.state {
            ResidentState::Running => Ok(None),
            _ => Err(pass_refusal(&record)),
        };
    }
    match record.state {
        ResidentState::Idle | ResidentState::Running => Ok(None),
        ResidentState::Completed => Err(format!(
            "Resident '{}' is complete; a new Resident is required to run it again",
            record.title
        )),
        ResidentState::Superseded => Err(superseded_refusal(runtime, &record, "manual input")),
        ResidentState::Paused => {
            if record.pause_reason != Some(PauseReason::User) {
                return Err(paused_refusal(&record, "Manual input"));
            }
            // A stale fence is refused before the state change, so a message
            // that would not have been accepted anyway never lifts a pause.
            if !runtime.history.command_started(&input.command_id)? {
                runtime.history.ensure_expected(input.expected_version)?;
            }
            let history = runtime.history.for_chat(&chat_id)?;
            let receipt = resume_to_idle(
                runtime,
                &history,
                &manual_input_resume_command_id(&input.command_id),
                fingerprint,
                &record,
                "manual_input",
                Some("user"),
            )?;
            Ok(Some(receipt.current_version))
        }
    }
}

/// The Chat a `start` or `enqueue` command addresses: its explicit target or
/// the current selection.
fn input_target_chat(
    runtime: &DesktopRuntime,
    input: &UiCommandInput,
) -> Result<Option<String>, String> {
    if let Some(target) = &input.target_id {
        return Ok(Some(target.clone()));
    }
    Ok(runtime
        .history
        .current_chat_identity()?
        .map(|identity| identity.chat_id.to_string()))
}

/// A payload value that is an actual id, never an absent or empty selection.
///
/// A `null` project is how an unstarted composer spells "I did not pick one";
/// for a Resident that is the same as carrying nothing, and the row fills it.
fn carried_id(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The refusal text for a synthesized pass whose Resident stopped being
/// `running` before the pass entered the command path.
///
/// It names the Resident and its current state, so a log reader can tell a
/// refused pass from a failure, and it starts with [`PASS_REFUSAL_PREFIX`] so
/// the pass driver settles the claimed item `cancelled` instead of failing it
/// and pausing a Resident the user already paused.
fn pass_refusal(record: &ResidentRecord) -> String {
    let state = enum_name(record.state);
    match record.pause_reason {
        Some(reason) => format!(
            "{PASS_REFUSAL_PREFIX}: Resident '{}' is now {state} ({}) and a pass may only start while it is running",
            record.title,
            enum_name(reason)
        ),
        None => format!(
            "{PASS_REFUSAL_PREFIX}: Resident '{}' is now {state} and a pass may only start while it is running",
            record.title
        ),
    }
}

/// The refusal text for an input a Resident's pause does not accept.
///
/// It names the Resident, the stored reason and the pause detail, so the user
/// sees which decision to make instead of a generic "paused". `actor` is the
/// input that was refused ("Manual input", "Run now"), so the refusal states
/// which of the two never lifts the pause.
fn paused_refusal(record: &ResidentRecord, actor: &str) -> String {
    let reason = record
        .pause_reason
        .map(enum_name)
        .unwrap_or_else(|| "paused".to_owned());
    match record.pause_detail.as_deref().map(str::trim) {
        Some(detail) if !detail.is_empty() => format!(
            "Resident '{}' is paused ({reason}): {detail}. {actor} never resumes this pause; resume the Resident explicitly to continue",
            record.title
        ),
        _ => format!(
            "Resident '{}' is paused ({reason}). {actor} never resumes this pause; resume the Resident explicitly to continue",
            record.title
        ),
    }
}

/// The audit identity of the resume one manual message performs.
///
/// It is derived rather than the message's own command identity: one command
/// identity is consumed once, and the pass this message stages needs its own.
fn manual_input_resume_command_id(command_id: &str) -> String {
    format!(
        "resident.manual-input.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-manual-input-v1:{command_id}").as_bytes()
        )[..40]
    )
}

/// Resolves and validates a Resident target before any mutation.
fn resident_target(
    runtime: &DesktopRuntime,
    input: &UiCommandInput,
) -> Result<ResidentTarget, String> {
    let chat_id = match &input.target_id {
        Some(target) => {
            // Distinguish a missing Chat from an ordinary Chat: both refuse,
            // but the reason the user sees must be exact.
            runtime.history.identity(target)?;
            target.clone()
        }
        None => runtime
            .history
            .current_chat_identity()?
            .ok_or("a Resident command requires a Resident target")?
            .chat_id
            .to_string(),
    };
    let record = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "Chat '{chat_id}' is not a Resident; resident commands never affect an ordinary Chat"
            )
        })?;
    let history = runtime.history.for_chat(&chat_id)?;
    Ok(ResidentTarget {
        chat_id,
        record,
        history,
    })
}

/// Appends one state-change fact for a Resident row.
fn append_state(
    history: &ChatHistory,
    input: &UiCommandInput,
    fingerprint: &str,
    record: &ResidentRecord,
    cause: &str,
    pass_cancelled: bool,
) -> Result<UiCommandReceipt, String> {
    append_state_as(
        history,
        &input.command_id,
        fingerprint,
        record,
        cause,
        pass_cancelled,
    )
}

/// Appends one state-change fact under an explicit event command ID.
fn append_state_as(
    history: &ChatHistory,
    command_id: &str,
    fingerprint: &str,
    record: &ResidentRecord,
    cause: &str,
    pass_cancelled: bool,
) -> Result<UiCommandReceipt, String> {
    let payload = json!({
        "residentId": record.chat_id,
        "state": enum_name(record.state),
        "reason": record.pause_reason.map(enum_name),
        "detail": record.pause_detail,
        "cause": cause,
        "passCancelled": pass_cancelled,
        "createdAt": super::super::history::now_label(),
    });
    let head = history.head()?;
    history.append(
        command_id,
        fingerprint,
        head,
        vec![("chat.resident-state-changed", payload)],
    )
}

/// Per-stream command ID for one Stop-all fan-out.
fn stop_all_command_id(command_id: &str, chat_id: &str) -> String {
    format!(
        "stop.{}",
        &super::super::digest::digest_bytes(
            format!("aworkit-resident-stop-all-v1:{command_id}:{chat_id}").as_bytes()
        )[..40]
    )
}

fn append_facts(
    history: &ChatHistory,
    input: &UiCommandInput,
    fingerprint: &str,
    facts: Vec<(&str, Value)>,
) -> Result<UiCommandReceipt, String> {
    let head = history.head()?;
    history.append(&input.command_id, fingerprint, head, facts)
}

fn acknowledged(input: &UiCommandInput, version: u64) -> UiCommandReceipt {
    UiCommandReceipt {
        command_id: input.command_id.clone(),
        accepted: true,
        current_version: version,
        reason: None,
        credential_mutation: None,
    }
}

/// Creates one source row and arms an interval cursor without admitting a pass.
fn create_source(
    runtime: &DesktopRuntime,
    resident: &ResidentRecord,
    input: &ResidentSourceInputDto,
    command_id: &str,
    ordinal: usize,
) -> Result<ResidentSource, String> {
    let kind = parse_kind(&input.kind)?;
    let source_id = match input.source_id.as_deref() {
        Some(source_id) if !source_id.trim().is_empty() => source_id.trim().to_owned(),
        _ => format!(
            "source.{}",
            &super::super::digest::digest_bytes(
                format!("aworkit-resident-source-v1:{command_id}:{ordinal}").as_bytes()
            )[..24]
        ),
    };
    let now = now_epoch_ms();
    // A stored watch source states its own defaults, and an interval source is
    // stored as the v2 schedule, so the supervisor, the snapshot and the UI all
    // read one configuration instead of each applying a different fallback.
    let config = super::sources::normalize_config(kind, input.config.clone());
    let next_due = super::sources::next_due_at(kind, &config, now);
    let stored = runtime
        .residents
        .upsert_source(&ResidentSource {
            source_id,
            chat_id: resident.chat_id.clone(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            kind,
            enabled: input.enabled.unwrap_or(true),
            config,
            prompt: input.prompt.clone(),
            next_due_at_epoch_ms: next_due,
            last_fired_at_epoch_ms: None,
            created_at_epoch_ms: now,
        })
        .map_err(|error| error.to_string())?;
    Ok(stored)
}

/// Replaces a source's configuration, prompt and enabled flag.
fn update_source(
    runtime: &DesktopRuntime,
    resident: &ResidentRecord,
    input: &ResidentSourceInputDto,
    source_id: &str,
) -> Result<ResidentSource, String> {
    let existing = runtime
        .residents
        .list_sources(&resident.chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|source| source.source_id == source_id)
        .ok_or_else(|| format!("source '{source_id}' disappeared"))?;
    let kind = parse_kind(&input.kind)?;
    let now = now_epoch_ms();
    let config = super::sources::normalize_config(kind, input.config.clone());
    // An unchanged schedule keeps its cursor, so editing a prompt never moves
    // the phase. A changed schedule is a new phase and is armed from now, the
    // same way a new source is: a daily anchor cannot inherit a fixed-rate
    // cursor.
    let next_due = if kind == ResidentSourceKind::Interval {
        match existing.next_due_at_epoch_ms {
            Some(due) if super::sources::same_schedule(&existing.config, &config) => Some(due),
            _ => super::sources::next_due_at(kind, &config, now),
        }
    } else {
        None
    };
    runtime
        .residents
        .upsert_source(&ResidentSource {
            source_id: source_id.to_owned(),
            chat_id: resident.chat_id.clone(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            kind,
            enabled: input.enabled.unwrap_or(existing.enabled),
            config,
            prompt: input.prompt.clone(),
            next_due_at_epoch_ms: next_due,
            last_fired_at_epoch_ms: existing.last_fired_at_epoch_ms,
            created_at_epoch_ms: existing.created_at_epoch_ms,
        })
        .map_err(|error| error.to_string())
}

fn source_payload(
    resident: &ResidentRecord,
    source: &ResidentSource,
    deleted: bool,
    created_at: &str,
) -> Value {
    json!({
        "residentId": resident.chat_id,
        "sourceId": source.source_id,
        "kind": enum_name(source.kind),
        "enabled": source.enabled,
        "hasPrompt": source.prompt.is_some(),
        "nextDueAtEpochMs": source.next_due_at_epoch_ms,
        "deleted": deleted,
        "createdAt": created_at,
    })
}

/// Host-local calendar day key (`YYYY-MM-DD`) used for budget accounting.
pub(super) fn local_day() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

fn parse_kind(value: &str) -> Result<ResidentSourceKind, String> {
    serde_json::from_value::<ResidentSourceKind>(Value::String(value.to_owned()))
        .map_err(|_| format!("source kind '{value}' must be 'interval', 'watch' or 'api'"))
}

fn parse_origin(value: &Value) -> Result<QueueOrigin, String> {
    let origin = value
        .as_str()
        .ok_or_else(|| "queue origin must be a string".to_owned())?;
    serde_json::from_value::<QueueOrigin>(Value::String(origin.to_owned())).map_err(|_| {
        format!("queue origin '{origin}' must be 'interval', 'watch', 'api' or 'manual'")
    })
}

/// Converts the UI's USD-per-day figure into the store's micro-dollars.
pub(super) fn usd_to_micros(value: f64) -> Result<i64, String> {
    if !value.is_finite() || value < 0.0 {
        return Err("dailyBudgetUsdPerDay must be a non-negative amount".into());
    }
    let micros = value * 1_000_000.0;
    if micros > i64::MAX as f64 {
        return Err("dailyBudgetUsdPerDay is too large".into());
    }
    Ok(micros.round() as i64)
}

/// Micro-dollars back to the UI money unit.
pub(super) fn micros_to_usd(value: i64) -> f64 {
    value as f64 / 1_000_000.0
}

/// A money amount for a human-readable detail string.
///
/// Sub-cent amounts keep four decimals so a small daily ceiling never reads as
/// zero in a pause explanation.
pub(super) fn format_usd(micros: i64) -> String {
    let usd = micros_to_usd(micros);
    if usd != 0.0 && usd.abs() < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// The snake_case name a serde enum stores, for event payloads.
fn enum_name<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

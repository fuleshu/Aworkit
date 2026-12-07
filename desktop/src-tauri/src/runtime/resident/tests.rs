//! Service-level tests for the Resident command surface.
//!
//! These exercise the real desktop runtime over a temporary profile: the same
//! command envelope the UI sends, the real Resident store and the real
//! canonical history. No provider call, timer or UI is involved.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use aworkit_capability_host::CancellationToken;
use aworkit_local_store::{
    NewQueueItem, PauseReason, QueueOrigin, QueueStatus, ResidentState, now_epoch_ms,
};
use aworkit_protocol::StableId;
use aworkit_trusted_core::MemoryCredentialStore;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::concurrency::dispatch_chat_command;
use super::super::digest::canonical_hash;
use super::super::dto::{
    ProviderCommitInput, SettingsCommitInput, SettingsV2CommitInput, UiCommandInput,
    WorkflowSaveAsInput, WorkflowTargetInput,
};
use super::super::pipeline::{
    WorkflowExecutionRequestV1, WorkflowExecutionResultV1, WorkflowExecutionStatusV1,
};
use super::super::service::DesktopRuntime;
use super::super::settings_v2::{
    ProjectConfigurationV2, WorkspaceConfigurationV2, WorkspaceKindV2,
};
use super::supervisor::ResidentSupervisor;
use super::types::{RESIDENT_BRANCH_ID, ResidentSnapshotDto};

fn open() -> (TempDir, DesktopRuntime) {
    let root = TempDir::new().expect("temporary profile");
    let runtime = DesktopRuntime::open_with_credential_store(
        root.path(),
        Arc::new(MemoryCredentialStore::default()),
    )
    .expect("desktop runtime");
    (root, runtime)
}

fn command(command_id: &str, action: &str, target: Option<&str>, payload: Value) -> UiCommandInput {
    UiCommandInput {
        schema_version: 1,
        command_id: command_id.into(),
        expected_version: 0,
        action: action.into(),
        target_id: target.map(str::to_owned),
        payload,
    }
}

fn new_resident(command_id: &str) -> UiCommandInput {
    command(
        command_id,
        "new_resident",
        None,
        json!({
            "title": "Nightly triage",
            "workflowId": "workflow.simple-chat",
            "dailyBudgetUsdPerDay": 2.5,
            "providerRetryLimit": 4,
            "sources": [{
                "kind": "interval",
                "config": {"intervalSeconds": 60, "jitterSeconds": 0},
                "prompt": "Triage the overnight queue."
            }]
        }),
    )
}

/// Creates one Resident and returns its Chat ID.
fn created(runtime: &mut DesktopRuntime) -> String {
    runtime
        .command(new_resident("cmd.resident.create"))
        .expect("create Resident");
    runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id
}

fn snapshot(runtime: &DesktopRuntime, chat_id: &str) -> ResidentSnapshotDto {
    runtime
        .resident_snapshot(chat_id)
        .expect("resident snapshot")
}

fn events(runtime: &DesktopRuntime, chat_id: &str) -> Vec<aworkit_local_store::Event> {
    runtime
        .history
        .events_for_chat(&StableId::parse(chat_id.to_owned()).expect("Chat ID"))
        .expect("Chat events")
}

fn admit(runtime: &DesktopRuntime, chat_id: &str, item_id: &str, origin: QueueOrigin) {
    runtime
        .residents
        .admit(&NewQueueItem {
            item_id: item_id.into(),
            chat_id: chat_id.into(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            source_id: None,
            origin,
            group_key: None,
            prompt: format!("prompt {item_id}"),
            payload: json!({}),
            prompt_id: None,
            idempotency_key: None,
            callback_url: None,
            created_at_epoch_ms: 1_000,
        })
        .expect("admit queue item");
}

#[test]
fn creating_a_resident_creates_a_selected_listed_resident_chat() {
    let (_root, mut runtime) = open();
    let receipt = runtime
        .command(new_resident("cmd.resident.create"))
        .expect("create Resident");
    assert!(receipt.accepted);

    let listed = runtime.snapshot(u64::MAX).expect("snapshot");
    let chat_id = listed.chat.chat_id.clone();
    assert_eq!(listed.chat.mode, "resident");
    assert_eq!(listed.chat.title, "Nightly triage");

    let row = listed
        .history
        .iter()
        .find(|row| row.chat_id == chat_id)
        .expect("the new Resident is listed");
    assert_eq!(row.mode, "resident");
    assert_eq!(row.title, "Nightly triage");
    let summary = row.resident.as_ref().expect("resident list summary");
    assert_eq!(summary.state, "idle");
    assert_eq!(summary.queue_depth, 0);
    assert!(
        summary.next_due_at_epoch_ms.is_some(),
        "an interval source is armed at creation"
    );

    let kinds = events(&runtime, &chat_id)
        .into_iter()
        .map(|event| event.kind)
        .collect::<Vec<_>>();
    assert!(kinds.iter().any(|kind| kind == "chat.resident-created"));
    assert!(
        kinds
            .iter()
            .any(|kind| kind == "chat.resident-source-changed")
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == "chat.resident-created")
            .count(),
        1
    );

    // The same command ID replays through the navigation receipt instead of
    // creating a second Resident.
    runtime
        .command(new_resident("cmd.resident.create"))
        .expect("replayed creation");
    assert_eq!(
        runtime.snapshot(u64::MAX).unwrap().history.len(),
        1,
        "one creation leaves one listed Chat"
    );
}

#[test]
fn resident_settings_and_sources_are_visible_in_the_snapshot() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);

    let view = snapshot(&runtime, &chat_id);
    assert_eq!(view.resident.title, "Nightly triage");
    assert_eq!(view.resident.workflow_id, "workflow.simple-chat");
    assert_eq!(view.resident.state, "idle");
    assert_eq!(view.resident.pause_reason, None);
    assert_eq!(view.resident.provider_retry_limit, 4);
    assert_eq!(view.resident.daily_budget_usd_per_day, Some(2.5));
    assert_eq!(view.sources.len(), 1);
    assert_eq!(view.sources[0].kind, "interval");
    assert!(view.sources[0].enabled);
    assert_eq!(view.queue.pending_count, 0);
    assert!(view.queue.running.is_none());
    assert!(view.queue.pending.is_empty());
    assert_eq!(view.usage_today.passes, 0);
    assert_eq!(view.usage_today.total_micros, 0);
    assert!(view.api_address.is_none());
    assert!(!view.unpriced);

    // The DTO is camelCase on the wire.
    let wire = serde_json::to_value(&view).expect("snapshot JSON");
    assert!(wire.get("usageToday").is_some());
    assert!(wire.get("apiAddress").is_some());
    assert!(wire.get("unpriced").is_some());
    assert!(
        wire["resident"]
            .get("dailyBudgetUsdPerDay")
            .is_some_and(|value| value.is_number())
    );
}

#[test]
fn pause_and_resume_move_the_state_and_are_idempotent() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);

    runtime
        .command(command(
            "cmd.resident.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause");
    let paused = snapshot(&runtime, &chat_id);
    assert_eq!(paused.resident.state, "paused");
    assert_eq!(paused.resident.pause_reason.as_deref(), Some("user"));

    let state_events = |runtime: &DesktopRuntime| {
        events(runtime, &chat_id)
            .into_iter()
            .filter(|event| event.kind == "chat.resident-state-changed")
            .count()
    };
    let after_pause = state_events(&runtime);
    runtime
        .command(command(
            "cmd.resident.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("replayed pause");
    assert_eq!(state_events(&runtime), after_pause);

    runtime
        .command(command(
            "cmd.resident.resume",
            "resident_resume",
            Some(&chat_id),
            json!({}),
        ))
        .expect("resume");
    let resumed = snapshot(&runtime, &chat_id);
    assert_eq!(resumed.resident.state, "idle");
    assert_eq!(resumed.resident.pause_reason, None);

    let error = runtime
        .command(command(
            "cmd.resident.resume-again",
            "resident_resume",
            Some(&chat_id),
            json!({}),
        ))
        .expect_err("an idle Resident cannot resume");
    assert!(error.contains("cannot be resumed"), "{error}");
}

#[test]
fn resident_actions_refuse_an_ordinary_chat() {
    let (_root, mut runtime) = open();
    runtime
        .command(command("cmd.chat.new", "new_chat", None, json!({})))
        .expect("new Chat");
    let chat_id = runtime.snapshot(u64::MAX).unwrap().chat.chat_id;
    assert_eq!(runtime.snapshot(u64::MAX).unwrap().chat.mode, "chat");

    let attempts = [
        ("resident_pause", json!({})),
        ("resident_resume", json!({})),
        ("resident_stop_pass", json!({})),
        ("resident_clear_queue", json!({})),
        (
            "resident_source_upsert",
            json!({"kind": "api", "config": {}}),
        ),
        ("resident_source_delete", json!({"sourceId": "source.x"})),
        ("resident_settings_update", json!({"title": "Renamed"})),
    ];
    for (index, (action, payload)) in attempts.into_iter().enumerate() {
        let error = runtime
            .command(command(
                &format!("cmd.resident.wrong-mode.{index}"),
                action,
                Some(&chat_id),
                payload,
            ))
            .expect_err("an ordinary Chat is never a Resident target");
        assert!(
            error.contains("is not a Resident"),
            "{action} refused with {error}"
        );
    }

    // No selection-based fallback may reach a Resident command either.
    let error = runtime
        .command(command(
            "cmd.resident.wrong-mode.default",
            "resident_pause",
            None,
            json!({}),
        ))
        .expect_err("the selected Chat is an ordinary Chat");
    assert!(error.contains("is not a Resident"), "{error}");
    assert!(runtime.resident_snapshot(&chat_id).is_err());
}

#[test]
fn source_crud_round_trips_through_the_command_surface() {
    let (root, mut runtime) = open();
    let chat_id = created(&mut runtime);

    runtime
        .command(command(
            "cmd.resident.source.watch",
            "resident_source_upsert",
            Some(&chat_id),
            json!({
                "kind": "watch",
                "config": {
                    "root": root.path().to_string_lossy(),
                    "recursive": true,
                    "ignoreGlobs": [".git/**"],
                    "settleMs": 250
                },
                "prompt": "Review the changed files."
            }),
        ))
        .expect("add watch source");
    let view = snapshot(&runtime, &chat_id);
    assert_eq!(view.sources.len(), 2);
    let watch = view
        .sources
        .iter()
        .find(|source| source.kind == "watch")
        .expect("watch source");
    assert!(watch.enabled);
    assert_eq!(watch.prompt.as_deref(), Some("Review the changed files."));
    let watch_id = watch.source_id.clone();

    runtime
        .command(command(
            "cmd.resident.source.disable",
            "resident_source_upsert",
            Some(&chat_id),
            json!({
                "sourceId": watch_id,
                "kind": "watch",
                "config": {"root": root.path().to_string_lossy(), "settleMs": 250},
                "enabled": false
            }),
        ))
        .expect("disable watch source");
    let view = snapshot(&runtime, &chat_id);
    let watch = view
        .sources
        .iter()
        .find(|source| source.source_id == watch_id)
        .expect("watch source");
    assert!(!watch.enabled, "the update preserves the source id");

    let error = runtime
        .command(command(
            "cmd.resident.source.invalid",
            "resident_source_upsert",
            Some(&chat_id),
            json!({"kind": "interval", "config": {"intervalSeconds": 5}}),
        ))
        .expect_err("an out-of-range interval is refused");
    assert!(error.contains("intervalSeconds"), "{error}");

    let error = runtime
        .command(command(
            "cmd.resident.source.unknown",
            "resident_source_upsert",
            Some(&chat_id),
            json!({"sourceId": "source.missing", "kind": "api", "config": {}}),
        ))
        .expect_err("an unknown source cannot be updated");
    assert!(error.contains("has no source"), "{error}");

    runtime
        .command(command(
            "cmd.resident.source.delete",
            "resident_source_delete",
            Some(&chat_id),
            json!({"sourceId": watch_id}),
        ))
        .expect("delete watch source");
    assert_eq!(snapshot(&runtime, &chat_id).sources.len(), 1);

    let source_events = events(&runtime, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-source-changed")
        .count();
    assert_eq!(source_events, 4, "create + watch + disable + delete");
}

#[test]
fn clearing_the_queue_respects_the_origin_filter() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.interval", QueueOrigin::Interval);
    admit(&runtime, &chat_id, "queue.api", QueueOrigin::Api);
    assert_eq!(snapshot(&runtime, &chat_id).queue.pending_count, 2);

    runtime
        .command(command(
            "cmd.resident.clear.api",
            "resident_clear_queue",
            Some(&chat_id),
            json!({"origin": "api"}),
        ))
        .expect("clear API prompts");
    let view = snapshot(&runtime, &chat_id);
    assert_eq!(view.queue.pending_count, 1);
    assert_eq!(view.queue.pending[0].origin, "interval");
    assert_eq!(
        view.queue.pending[0].prompt_preview,
        "prompt queue.interval"
    );

    runtime
        .command(command(
            "cmd.resident.clear.all",
            "resident_clear_queue",
            Some(&chat_id),
            json!({}),
        ))
        .expect("clear the rest");
    assert_eq!(snapshot(&runtime, &chat_id).queue.pending_count, 0);

    let error = runtime
        .command(command(
            "cmd.resident.clear.bad-origin",
            "resident_clear_queue",
            Some(&chat_id),
            json!({"origin": "carrier-pigeon"}),
        ))
        .expect_err("an unknown origin is refused");
    assert!(error.contains("queue origin"), "{error}");

    let cleared = events(&runtime, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-queue-cleared")
        .count();
    assert_eq!(cleared, 2);
}

#[test]
fn settings_update_changes_title_budget_and_retry_limit() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);

    runtime
        .command(command(
            "cmd.resident.settings",
            "resident_settings_update",
            Some(&chat_id),
            json!({
                "title": "Morning triage",
                "dailyBudgetUsdPerDay": 7.0,
                "providerRetryLimit": 2,
                "prompt": "Morning check of {source} at {time}."
            }),
        ))
        .expect("update settings");
    let view = snapshot(&runtime, &chat_id);
    assert_eq!(view.resident.title, "Morning triage");
    assert_eq!(view.resident.daily_budget_usd_per_day, Some(7.0));
    assert_eq!(view.resident.provider_retry_limit, 2);
    assert_eq!(
        view.resident.prompt.as_deref(),
        Some("Morning check of {source} at {time}."),
        "the standing prompt is part of the snapshot"
    );
    let row = runtime
        .snapshot(u64::MAX)
        .unwrap()
        .history
        .into_iter()
        .find(|row| row.chat_id == chat_id)
        .expect("listed");
    assert_eq!(
        row.title, "Morning triage",
        "the sidebar follows the rename"
    );

    // An explicit null clears the ceiling; an omitted field keeps its value.
    runtime
        .command(command(
            "cmd.resident.settings.clear-budget",
            "resident_settings_update",
            Some(&chat_id),
            json!({"dailyBudgetUsdPerDay": null}),
        ))
        .expect("clear the budget");
    let view = snapshot(&runtime, &chat_id);
    assert_eq!(view.resident.daily_budget_usd_per_day, None);
    assert_eq!(view.resident.provider_retry_limit, 2);
    assert_eq!(
        view.resident.prompt.as_deref(),
        Some("Morning check of {source} at {time}."),
        "an omitted prompt keeps its stored value"
    );

    // An explicit null clears the standing prompt.
    runtime
        .command(command(
            "cmd.resident.settings.clear-prompt",
            "resident_settings_update",
            Some(&chat_id),
            json!({"prompt": null}),
        ))
        .expect("clear the prompt");
    assert_eq!(snapshot(&runtime, &chat_id).resident.prompt, None);

    let error = runtime
        .command(command(
            "cmd.resident.settings.empty",
            "resident_settings_update",
            Some(&chat_id),
            json!({}),
        ))
        .expect_err("a settings update needs one setting");
    assert!(error.contains("at least one setting"), "{error}");
}

#[test]
fn stop_all_pauses_every_resident_without_a_target() {
    let (_root, mut runtime) = open();
    let first = created(&mut runtime);
    runtime
        .command(new_resident("cmd.resident.create.2"))
        .expect("second Resident");
    let second = runtime.snapshot(u64::MAX).unwrap().chat.chat_id;

    let receipt = runtime
        .command(command(
            "cmd.resident.stop-all",
            "resident_stop_all",
            None,
            json!({}),
        ))
        .expect("stop all");
    assert!(receipt.accepted);
    for chat_id in [&first, &second] {
        let view = snapshot(&runtime, chat_id);
        assert_eq!(view.resident.state, "paused");
        assert_eq!(view.resident.pause_reason.as_deref(), Some("user"));
    }

    // A repeated Stop all changes nothing.
    let receipt = runtime
        .command(command(
            "cmd.resident.stop-all.again",
            "resident_stop_all",
            None,
            json!({}),
        ))
        .expect("stop all again");
    assert!(receipt.accepted);
    assert_eq!(
        receipt.reason.as_deref(),
        Some("No running Resident needed stopping.")
    );
}

#[test]
fn stopping_an_idle_resident_leaves_no_stale_cancellation_marker() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    let controller = runtime.cancellation_controller();

    runtime
        .command(command(
            "cmd.resident.stop-idle",
            "resident_stop_pass",
            Some(&chat_id),
            json!({}),
        ))
        .expect("stop an idle Resident");
    assert_eq!(snapshot(&runtime, &chat_id).resident.state, "idle");

    // A later stop request for the same chat must not find an early marker left
    // by the idle Stop; otherwise it would cancel the Resident's next pass.
    assert!(
        !controller
            .request_stop(&chat_id, "cmd.resident.probe.after-pass")
            .expect("an idle Stop must not leave a pending stop request"),
        "no live pass was registered"
    );
    controller.discard_request("cmd.resident.probe.after-pass");

    runtime
        .command(command(
            "cmd.resident.stop-all.idle",
            "resident_stop_all",
            None,
            json!({}),
        ))
        .expect("stop all over idle Residents");
    assert!(
        !controller
            .request_stop(&chat_id, "cmd.resident.probe.after-all")
            .expect("Stop all must not leave a pending stop request"),
        "no live pass was registered"
    );
    controller.discard_request("cmd.resident.probe.after-all");

    // A second Stop all with a different command id must not hit "another Stop
    // request is already pending".
    runtime
        .command(command(
            "cmd.resident.stop-all.again",
            "resident_stop_all",
            None,
            json!({}),
        ))
        .expect("a second Stop all must not fail on a stale marker");
}

#[test]
fn creation_refuses_unknown_workflow_project_and_approval_nodes() {
    let (_root, mut runtime) = open();

    let error = runtime
        .command(command(
            "cmd.resident.unknown-workflow",
            "new_resident",
            None,
            json!({"title": "Missing", "workflowId": "workflow.does-not-exist"}),
        ))
        .expect_err("unknown workflow");
    assert!(error.contains("does not exist"), "{error}");

    let error = runtime
        .command(command(
            "cmd.resident.unknown-project",
            "new_resident",
            None,
            json!({
                "title": "Missing project",
                "workflowId": "workflow.simple-chat",
                "projectId": "project.does-not-exist"
            }),
        ))
        .expect_err("unknown project");
    assert!(error.contains("is not saved"), "{error}");

    let saved = runtime
        .workflow_save_as(WorkflowSaveAsInput {
            command_id: "cmd.workflow.approval".into(),
            name: "Approval gate".into(),
            document: json!({
                "schemaVersion": 1,
                "name": "Approval gate",
                "nodes": [
                    {"id": "input.1", "label": "Input", "type": "input"},
                    {"id": "agent.1", "label": "Agent", "type": "agent",
                     "configuration": {"modelTierId": "tier:balanced", "toolIds": []}},
                    {"id": "approval.1", "label": "Review the plan", "type": "approval",
                     "configuration": {"title": "Continue?"}},
                    {"id": "output.1", "label": "Output", "type": "output"},
                    {"id": "wait.1", "label": "Wait for input", "type": "wait"}
                ],
                "edges": [
                    {"id": "input-agent", "source": "input.1", "target": "agent.1"},
                    {"id": "agent-approval", "source": "agent.1", "target": "approval.1"},
                    {"id": "approval-output", "source": "approval.1", "target": "output.1"},
                    {"id": "output-wait", "source": "output.1", "target": "wait.1"}
                ]
            }),
        })
        .expect("save approval workflow");
    let error = runtime
        .command(command(
            "cmd.resident.approval",
            "new_resident",
            None,
            json!({"title": "Approval Resident", "workflowId": saved.workflow_id}),
        ))
        .expect_err("an approval workflow cannot become a Resident");
    assert!(error.contains("Review the plan"), "{error}");
    assert!(error.contains("approval"), "{error}");
}

#[test]
fn a_manual_start_is_bound_to_the_residents_stored_workflow() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);

    // A start that names another workflow is refused before anything freezes,
    // and the refusal names both the Resident and the workflow it was created
    // with, so the contradiction is visible instead of silently coerced.
    let version = runtime.snapshot(u64::MAX).expect("snapshot").version;
    let mut mismatched = command(
        "cmd.resident.start.mismatch",
        "start",
        Some(&chat_id),
        json!({
            "workflowId": "workflow.other",
            "input": "Triage the overnight queue.",
            "attachments": []
        }),
    );
    mismatched.expected_version = version;
    let error = runtime
        .command(mismatched)
        .expect_err("a different workflow must be refused");
    assert!(error.contains("bound to workflow"), "{error}");
    assert!(error.contains("Nightly triage"), "{error}");
    assert!(error.contains("workflow.simple-chat"), "{error}");
    let refused = runtime.snapshot(u64::MAX).expect("snapshot");
    assert!(
        refused.chat.workflow_id.is_none(),
        "the refused start froze no workflow"
    );
    assert!(!refused.chat.locked_workflow);

    // A manual first message that names no workflow at all starts the stored
    // one: the first pass freezes the Resident's workflow, never a remembered
    // Chat default.
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "bound answer")));
    let version = runtime.snapshot(u64::MAX).expect("snapshot").version;
    let mut bound = command(
        "cmd.resident.start.stored",
        "start",
        Some(&chat_id),
        json!({"input": "Triage the overnight queue.", "attachments": []}),
    );
    bound.expected_version = version;
    runtime
        .command(bound)
        .expect("the stored workflow starts the first pass");
    let started = runtime.snapshot(u64::MAX).expect("snapshot");
    assert_eq!(started.chat.mode, "resident");
    assert_eq!(
        started.chat.workflow_id.as_deref(),
        Some("workflow.simple-chat")
    );
    let frozen = runtime
        .history
        .for_chat(&chat_id)
        .expect("Chat history")
        .frozen_context(&StableId::parse(chat_id.clone()).expect("Chat ID"))
        .expect("frozen context")
        .expect("the first pass froze its context");
    assert_eq!(frozen.context.workflow_id, "workflow.simple-chat");
    assert!(
        frozen.context.project.is_none(),
        "a Resident created without a project never inherits the remembered one"
    );
}

// ---------------------------------------------------------------------------
// Manual input and the Resident dispatch gate
// ---------------------------------------------------------------------------

/// Runs one command with the Chat's current head as its fence.
fn send_at_head(runtime: &mut DesktopRuntime, mut input: UiCommandInput) -> Result<(), String> {
    input.expected_version = runtime.snapshot(u64::MAX).expect("snapshot").version;
    runtime.command(input).map(|_| ())
}

/// One real manual pass, so the stream has a conversation a composer can extend.
fn seed_conversation(runtime: &mut DesktopRuntime, chat_id: &str, command_id: &str) {
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "gate answer")));
    send_at_head(
        runtime,
        command(
            command_id,
            "start",
            Some(chat_id),
            json!({"input": "first question", "attachments": []}),
        ),
    )
    .expect("the first manual pass runs");
}

fn event_count(runtime: &DesktopRuntime, chat_id: &str) -> usize {
    events(runtime, chat_id).len()
}

#[test]
fn manual_input_after_a_user_pause_resumes_the_resident_and_runs() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    seed_conversation(&mut runtime, &chat_id, "cmd.gate.seed");
    assert_eq!(snapshot(&runtime, &chat_id).resident.state, "idle");

    send_at_head(
        &mut runtime,
        command(
            "cmd.gate.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ),
    )
    .expect("pause");
    let paused = snapshot(&runtime, &chat_id);
    assert_eq!(paused.resident.state, "paused");
    assert_eq!(paused.resident.pause_reason.as_deref(), Some("user"));

    // A user pause is the one pause typing may lift: the transition is durable
    // and audited before the pass stages, and the pass still runs.
    send_at_head(
        &mut runtime,
        command(
            "cmd.gate.say",
            "enqueue",
            Some(&chat_id),
            json!({"input": "second question", "attachments": []}),
        ),
    )
    .expect("typing after a user pause resumes the Resident");
    let resumed = snapshot(&runtime, &chat_id);
    assert_eq!(resumed.resident.state, "idle");
    assert_eq!(resumed.resident.pause_reason, None);

    let audit = events(&runtime, &chat_id)
        .into_iter()
        .find(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload.get("cause").and_then(Value::as_str) == Some("manual_input")
        })
        .expect("the manual resume is audited");
    assert_eq!(
        audit.payload.get("state").and_then(Value::as_str),
        Some("idle")
    );
    assert_eq!(
        audit.payload.get("reason").and_then(Value::as_str),
        Some("user")
    );

    let conversation = runtime.history.conversation().expect("conversation");
    assert!(
        conversation
            .iter()
            .any(|message| message.role == "user" && message.content == "second question"),
        "the manual message reached the pass: {conversation:?}"
    );
    assert!(
        conversation
            .iter()
            .any(|message| message.role == "assistant" && message.content == "gate answer"),
        "the pass produced its answer: {conversation:?}"
    );
}

#[test]
fn a_non_user_pause_refuses_manual_input_and_keeps_the_pause() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    seed_conversation(&mut runtime, &chat_id, "cmd.gate.seed.refusal");

    for (reason, detail) in [
        (
            PauseReason::ProviderFailure,
            "the provider failed ten times in a row",
        ),
        (PauseReason::Budget, "the daily budget of $2.50 is spent"),
        (
            PauseReason::Configuration,
            "model tier 'tier:balanced' is unavailable",
        ),
        (PauseReason::Dependency, "the watched root is missing"),
        (
            PauseReason::Interrupted,
            "the application stopped in the middle of a pass",
        ),
    ] {
        runtime
            .residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(reason),
                Some(detail),
                now_epoch_ms(),
            )
            .expect("set the pause");
        let reason_name = serde_json::to_value(reason)
            .expect("reason name")
            .as_str()
            .expect("reason string")
            .to_owned();
        let before = event_count(&runtime, &chat_id);
        let error = send_at_head(
            &mut runtime,
            command(
                &format!("cmd.gate.refused.{reason_name}"),
                "enqueue",
                Some(&chat_id),
                json!({"input": "drive past the pause", "attachments": []}),
            ),
        )
        .expect_err("a pause the user did not ask for refuses manual input");
        assert!(error.contains("Nightly triage"), "{error}");
        assert!(error.contains(&reason_name), "{error}");
        assert!(error.contains(detail), "{error}");
        assert!(error.contains("resume"), "{error}");

        let record = runtime
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("the Resident exists");
        assert_eq!(record.state, ResidentState::Paused);
        assert_eq!(record.pause_reason, Some(reason));
        assert_eq!(
            event_count(&runtime, &chat_id),
            before,
            "a refusal writes nothing"
        );
    }
}

#[test]
fn a_completed_resident_refuses_manual_input() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    runtime
        .residents
        .set_resident_state(
            &chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Completed,
            None,
            None,
            now_epoch_ms(),
        )
        .expect("complete the Resident");

    for (action, command_id) in [
        ("start", "cmd.gate.completed.start"),
        ("enqueue", "cmd.gate.completed.enqueue"),
    ] {
        let error = send_at_head(
            &mut runtime,
            command(
                command_id,
                action,
                Some(&chat_id),
                json!({"input": "anything", "attachments": []}),
            ),
        )
        .expect_err("a completed Resident is terminal");
        assert!(error.contains("Nightly triage"), "{error}");
        assert!(error.contains("complete"), "{error}");
        assert!(error.contains("new Resident"), "{error}");
    }
    let record = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("the Resident exists");
    assert_eq!(record.state, ResidentState::Completed);
}

#[test]
fn a_manual_first_start_after_a_user_pause_resumes_then_freezes() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "first answer")));

    send_at_head(
        &mut runtime,
        command(
            "cmd.gate.early.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ),
    )
    .expect("pause before the first pass");
    let head_before = runtime.history.head().expect("head");
    send_at_head(
        &mut runtime,
        command(
            "cmd.gate.early.start",
            "start",
            Some(&chat_id),
            json!({"input": "first question", "attachments": []}),
        ),
    )
    .expect("a user pause is lifted by the first manual start");

    let resumed = snapshot(&runtime, &chat_id);
    assert_eq!(resumed.resident.state, "idle");
    assert_eq!(resumed.resident.pause_reason, None);
    let chat = runtime.snapshot(u64::MAX).expect("snapshot").chat;
    assert_eq!(chat.workflow_id.as_deref(), Some("workflow.simple-chat"));
    assert!(chat.locked_workflow, "the pass froze its workflow");

    // The frozen record states the head it was built on. It must be later than
    // the head the paused Resident had, which is only true if the resume fact
    // was appended before anything was staged or frozen.
    let frozen = runtime
        .history
        .frozen_context(&StableId::parse(chat_id.clone()).expect("Chat ID"))
        .expect("frozen context read")
        .expect("the first pass froze its context");
    assert!(
        frozen.context.history_base_head > head_before,
        "the resume precedes the freeze: frozen at {}, paused head {head_before}",
        frozen.context.history_base_head
    );
    let conversation = runtime.history.conversation().expect("conversation");
    assert!(
        conversation
            .iter()
            .any(|message| message.content == "first question"),
        "{conversation:?}"
    );
}

#[test]
fn an_ordinary_chat_is_unaffected_by_the_resident_gate() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "chat answer")));
    runtime
        .command(command("cmd.gate.chat.new", "new_chat", None, json!({})))
        .expect("new Chat");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    assert!(
        !runtime.is_resident_chat(&chat_id).expect("stream mode"),
        "the new Chat is not a Resident"
    );

    runtime
        .command(command(
            "cmd.gate.chat.start",
            "start",
            Some(&chat_id),
            json!({
                "workflowId": "workflow.simple-chat",
                "input": "hello",
                "attachments": []
            }),
        ))
        .expect("an ordinary Chat starts as before");
    let chat = runtime.snapshot(u64::MAX).expect("snapshot").chat;
    assert_eq!(chat.mode, "chat");
    assert_eq!(chat.workflow_id.as_deref(), Some("workflow.simple-chat"));
    let conversation = runtime.history.conversation().expect("conversation");
    assert!(
        conversation
            .iter()
            .any(|message| message.content == "hello"),
        "{conversation:?}"
    );
}

// ---------------------------------------------------------------------------
// Supervisor and pass driver
// ---------------------------------------------------------------------------

/// Configures the provider/model Settings a first pass freezes its context from.
/// No connection is ever made: the hermetic pipeline below replaces execution.
fn configure(runtime: &mut DesktopRuntime) {
    runtime
        .settings_commit(SettingsCommitInput {
            command_id: "settings.resident.configure".into(),
            expected_version: 1,
            appearance: "system".into(),
            portable_history_enabled: false,
            provider: ProviderCommitInput {
                base_url: "http://127.0.0.1:9999/v1".into(),
                model: "fixture-model".into(),
                credential_action: "keep".into(),
                api_key: None,
            },
        })
        .expect("configure the provider");
}

/// A successful pipeline result for one real command request.
fn fixture_result(request: &WorkflowExecutionRequestV1, text: &str) -> WorkflowExecutionResultV1 {
    let id = |value: &str| StableId::parse(value.to_owned()).expect("fixture id");
    WorkflowExecutionResultV1 {
        request_id: request.request_id.clone(),
        chat_id: request.chat_id.clone(),
        run_id: request.run_id.clone(),
        snapshot_id: id("snapshot.resident.fixture"),
        snapshot_hash: format!("sha256:{}", "1".repeat(64)),
        authority_manifest_id: id("manifest.resident.fixture"),
        worker_invocation_id: id("invocation.worker.resident"),
        broker_invocation_id: id("invocation.broker.resident"),
        outcome_hash: format!("sha256:{}", "2".repeat(64)),
        status: WorkflowExecutionStatusV1::Succeeded,
        assistant_text: Some(text.to_owned()),
        reasoning: None,
        error: None,
        model: request.provider.model.clone(),
        input_units: 3,
        output_units: 4,
        cached_input_units: None,
        uncached_input_units: None,
        model_turns: 1,
        tool_calls: 0,
        tool_activity: Vec::new(),
        node_activity: Vec::new(),
        approval: None,
        replayed: false,
    }
}

/// Waits for the pass thread to reach a durable condition.
///
/// This is a test deadline for a real background thread, not a product limit:
/// a pass that never settles fails the test instead of hanging the suite.
fn wait_until(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    mut settled: impl FnMut(&DesktopRuntime) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        {
            let core = runtime.lock().expect("runtime lock");
            if settled(&core) {
                return;
            }
        }
        assert!(Instant::now() < deadline, "the Resident pass never settled");
        thread::sleep(Duration::from_millis(10));
    }
}

fn item(runtime: &DesktopRuntime, item_id: &str) -> aworkit_local_store::QueueItem {
    runtime
        .residents
        .get_item(item_id)
        .expect("queue row")
        .unwrap_or_else(|| panic!("queue item '{item_id}' exists"))
}

#[test]
fn a_queued_item_runs_as_a_real_pass_and_settles_with_its_result() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.pass.1", QueueOrigin::Interval);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "fixture answer")));

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        item(core, "queue.pass.1").status == QueueStatus::Completed
            && core.history.events_for_chat(&identity).is_ok_and(|events| {
                events
                    .iter()
                    .any(|event| event.kind == "chat.resident-pass-finished")
            })
    });

    let core = runtime.lock().expect("runtime lock");
    let settled = item(&core, "queue.pass.1");
    assert_eq!(settled.status, QueueStatus::Completed);
    assert_eq!(settled.result_text.as_deref(), Some("fixture answer"));
    let (start, end) = (
        settled.result_sequence_start.expect("a recorded range"),
        settled.result_sequence_end.expect("a recorded range"),
    );
    assert!(start <= end, "the pass range is ordered");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Idle);
    assert_eq!(record.last_pass_outcome.as_deref(), Some("completed"));

    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    let kinds = events
        .iter()
        .map(|event| event.kind.as_str())
        .collect::<Vec<_>>();
    assert!(kinds.contains(&"chat.resident-pass-started"));
    assert!(kinds.contains(&"chat.resident-pass-finished"));
    let rejected = events
        .iter()
        .find(|event| event.kind == "chat.resident-pass-finished")
        .expect("pass-finished fact");
    assert_eq!(rejected.payload["itemId"], "queue.pass.1");
    assert_eq!(rejected.payload["status"], "completed");
    assert_eq!(rejected.payload["hasResult"], true);
    assert!(
        events
            .iter()
            .any(|event| event.kind == "message.assistant"
                && event.payload["body"] == "fixture answer"),
        "the pass committed the model answer through the normal command path"
    );
}

#[test]
fn a_pass_that_reaches_a_completion_node_completes_the_resident_and_drops_pending_items() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    admit(
        &runtime,
        &chat_id,
        "queue.complete.1",
        QueueOrigin::Interval,
    );
    admit(&runtime, &chat_id, "queue.complete.2", QueueOrigin::Api);

    // The real pipeline commits a graph node's spans; the hermetic hook does the
    // same for the terminal `completion` node so completion is decided from
    // committed evidence, never from text.
    let history = runtime.history.for_chat(&chat_id).expect("bound history");
    runtime.install_test_pipeline(move |request| {
        let node_span = format!(
            "span.node.{}.{}.completion.1",
            request.run_id, request.request_id
        );
        let run_span = format!("span.run.{}.{}", request.run_id, request.request_id);
        let details = json!({
            "nodeId": "completion.1",
            "nodeType": "completion",
            "label": "Done",
        });
        let mut started = json!({
            "schemaVersion": 1,
            "requestId": request.request_id.to_string(),
            "runId": request.run_id.to_string(),
            "spanId": node_span,
            "parentSpanId": run_span,
            "spanKind": "graph_node",
            "semanticRole": "completion",
            "title": "Done",
            "status": "running",
            "createdAt": "fixture",
            "hasInput": false,
            "input": Value::Null,
        });
        let mut completed = json!({
            "schemaVersion": 1,
            "requestId": request.request_id.to_string(),
            "runId": request.run_id.to_string(),
            "spanId": node_span,
            "status": "completed",
            "body": "Workflow completed.",
            "createdAt": "fixture",
            "hasOutput": false,
            "output": Value::Null,
        });
        for payload in [&mut started, &mut completed] {
            if let Some(object) = payload.as_object_mut() {
                object.extend(details.as_object().cloned().unwrap_or_default());
            }
        }
        let facts = vec![("span.started", started), ("span.completed", completed)];
        let command_id = format!("{}.nodes", request.request_id);
        let fingerprint = canonical_hash(&json!({"commandId": command_id, "facts": &facts}))?;
        let head = history.head()?;
        history.append(&command_id, &fingerprint, head, facts)?;
        Ok(fixture_result(&request, "finished"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        let terminal = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .is_some_and(|record| record.state == ResidentState::Completed);
        let committed = core.history.events_for_chat(&identity).is_ok_and(|events| {
            events
                .iter()
                .any(|event| event.kind == "chat.resident-completed")
        });
        terminal && committed
    });

    let core = runtime.lock().expect("runtime lock");
    assert_eq!(
        item(&core, "queue.complete.1").status,
        QueueStatus::Completed
    );
    assert_eq!(
        item(&core, "queue.complete.2").status,
        QueueStatus::Dropped,
        "entering completed drops the pending queue through the store rule"
    );
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    assert!(
        events
            .iter()
            .any(|event| event.kind == "chat.resident-completed"),
        "the terminal transition is committed"
    );
    assert!(
        !events
            .iter()
            .any(|event| event.kind == "chat.resident-pass-started"
                && event.payload["itemId"] == "queue.complete.2"),
        "a completed Resident dispatches nothing else"
    );
}

#[test]
fn startup_recovery_pauses_a_resident_left_running_and_never_replays_the_pass() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.crash.1", QueueOrigin::Interval);
    runtime
        .residents
        .claim_next(&chat_id, RESIDENT_BRANCH_ID, 1_000)
        .expect("claim")
        .expect("a pending item was claimed");

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.startup_recovery().expect("startup recovery");

    {
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(record.state, ResidentState::Paused);
        assert_eq!(record.pause_reason, Some(PauseReason::Interrupted));
        let crashed = item(&core, "queue.crash.1");
        assert_eq!(crashed.status, QueueStatus::Failed);
        assert_eq!(crashed.error.as_deref(), Some("interrupted"));

        let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
        let events = core.history.events_for_chat(&identity).expect("events");
        assert!(
            !events
                .iter()
                .any(|event| event.kind == "chat.resident-pass-started"),
            "recovery never replays a pass"
        );
        let state = events
            .iter()
            .find(|event| event.kind == "chat.resident-state-changed")
            .expect("the pause is audited");
        assert_eq!(state.payload["cause"], "startup_recovery");
        assert_eq!(state.payload["reason"], "interrupted");
        assert_eq!(state.payload["failedItemIds"], json!(["queue.crash.1"]));
    }

    // Recovery is idempotent: a second startup appends nothing new.
    supervisor.startup_recovery().expect("second recovery");
    let core = runtime.lock().expect("runtime lock");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "chat.resident-state-changed")
            .count(),
        1
    );
}

#[test]
fn a_stop_does_not_leak_into_the_next_queued_pass() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.stop.1", QueueOrigin::Api);
    admit(&runtime, &chat_id, "queue.stop.2", QueueOrigin::Api);

    // The first pass registers for cancellation exactly as the real pipeline
    // does, then blocks until the test releases it or Stop cancels the token.
    // The second pass answers at once. Both go through the real command path.
    let calls = Arc::new(AtomicUsize::new(0));
    let (started, started_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let started = Mutex::new(started);
    let release_rx = Mutex::new(release_rx);
    let controller = runtime.cancellation_controller();
    runtime.install_test_pipeline(move |request| {
        let call = calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let token = CancellationToken::default();
            let _active = controller.register(
                request.chat_id.as_str(),
                request.run_id.as_str(),
                token.clone(),
            )?;
            started.lock().expect("started sender").send(()).ok();
            while !token.is_cancelled() {
                match release_rx
                    .lock()
                    .expect("release receiver")
                    .recv_timeout(Duration::from_millis(10))
                {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
        Ok(fixture_result(&request, &format!("answer {call}")))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the first pass reached the pipeline");

    dispatch_chat_command(
        Arc::clone(&runtime),
        command(
            "cmd.resident.stop-running",
            "resident_stop_pass",
            Some(&chat_id),
            json!({}),
        ),
    )
    .expect("stop the running pass");
    release.send(()).expect("release the pipeline");

    wait_until(&runtime, |core| {
        item(core, "queue.stop.1").status == QueueStatus::Cancelled
    });
    {
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(
            record.state,
            ResidentState::Idle,
            "Stop pass leaves the Resident idle when no pause was requested"
        );
    }

    // The next item must run as its own pass, not inherit the Stop marker. The
    // pump skips the Chat until the first pass thread leaves its in-flight set.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        supervisor.tick().expect("dispatch tick");
        {
            let core = runtime.lock().expect("runtime lock");
            if item(&core, "queue.stop.2").status == QueueStatus::Completed {
                break;
            }
        }
        assert!(Instant::now() < deadline, "the next pass never completed");
        thread::sleep(Duration::from_millis(20));
    }

    let core = runtime.lock().expect("runtime lock");
    let next = item(&core, "queue.stop.2");
    assert_eq!(next.status, QueueStatus::Completed);
    assert_eq!(next.result_text.as_deref(), Some("answer 1"));
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.last_pass_outcome.as_deref(), Some("completed"));
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    assert!(
        !events.iter().any(|event| event.kind == "chat.turn_stopped"
            && event.payload["commandId"] == "resident.queue.stop.2"),
        "the second pass was never stopped"
    );
}

/// Stop all must reach a manual composer pass.
///
/// A manual pass leaves the Resident's durable row `idle` for its whole
/// lifetime, so the durable state alone cannot tell that work is in flight. The
/// Chat command registry can, and Stop all signals exactly the Residents it
/// names — cancelling the pass through the same controller an ordinary Chat
/// Stop uses, then pausing the Resident.
#[test]
fn stop_all_cancels_a_manual_pass_on_an_idle_resident() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);

    // The manual pass registers for cancellation exactly as the real pipeline
    // does, then waits for Stop, so the test is a cancellation and not a
    // timing race.
    let (started, started_rx) = mpsc::channel();
    let started = Mutex::new(started);
    let controller = runtime.cancellation_controller();
    runtime.install_test_pipeline(move |request| {
        let token = CancellationToken::default();
        let _active = controller.register(
            request.chat_id.as_str(),
            request.run_id.as_str(),
            token.clone(),
        )?;
        started.lock().expect("started sender").send(()).ok();
        while !token.is_cancelled() {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(fixture_result(&request, "stopped"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let head = {
        let core = runtime.lock().expect("runtime lock");
        core.history
            .for_chat(&chat_id)
            .expect("bound history")
            .head()
            .expect("head")
    };
    let mut manual = command(
        "cmd.resident.manual.start",
        "start",
        Some(&chat_id),
        json!({"input": "Triage now.", "attachments": []}),
    );
    manual.expected_version = head;
    let worker = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || dispatch_chat_command(runtime, manual))
    };
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the manual pass reached the pipeline");
    {
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(
            record.state,
            ResidentState::Idle,
            "a manual pass leaves the durable row idle while it runs"
        );
    }

    let receipt = runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.stop-all.manual",
            "resident_stop_all",
            None,
            json!({}),
        ))
        .expect("stop all over a manual pass");
    assert!(receipt.accepted);
    // Wait for the ordinary Stop evidence with a deadline, so a Stop all that
    // missed the manual pass fails the test instead of hanging the suite.
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        core.history
            .events_for_chat(&identity)
            .is_ok_and(|events| events.iter().any(|event| event.kind == "chat.turn_stopped"))
    });
    let settled = worker.join().expect("the manual pass thread");
    assert!(
        settled.is_ok(),
        "the stopped manual pass settles: {settled:?}"
    );

    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Paused);
    assert_eq!(record.pause_reason, Some(PauseReason::User));
    let events = core.history.events_for_chat(&identity).expect("events");
    assert!(
        events.iter().any(|event| event.kind == "chat.turn_stopped"
            && event.payload["stopCommandId"] == "cmd.resident.stop-all.manual"),
        "Stop all cancels the manual pass through the ordinary Stop path"
    );
    let state = events
        .iter()
        .find(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload["cause"] == "stop_all"
                && event.payload["state"] == "paused"
        })
        .expect("the Stop-all pause is audited");
    assert_eq!(state.payload["reason"], "user");
    assert_eq!(
        state.payload["passCancelled"], true,
        "the audit fact reports that a live pass was cancelled"
    );
}

/// A claim does not authorize a pass forever: Pause/Stop all between the claim
/// and the command path must win.
///
/// The supervisor claims the oldest item (Resident becomes `running`) and then
/// the pass thread waits for the Chat command lease. Pausing inside that wait
/// leaves a claimed pass that never entered the command path; it settles
/// `cancelled` and the Resident keeps the pause the user asked for, instead of
/// being paused a second time with a different reason.
#[test]
fn a_pause_during_the_claim_wait_settles_the_pass_cancelled() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.pause.wait", QueueOrigin::Api);

    // Hold the Chat command lease so the claimed pass cannot enter the command
    // path: exactly the window between the claim and dispatch.
    let lease = runtime
        .chat_commands()
        .reserve(&chat_id, "cmd.test.lease-holder")
        .expect("hold the Chat lease");
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    runtime.install_test_pipeline(move |request| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(fixture_result(&request, "a refused pass must never run"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("claim the queued pass");
    wait_until(&runtime, |core| {
        item(core, "queue.pause.wait").status == QueueStatus::Running
    });
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");

    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.pause.waiting",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause while the claimed pass waits for the lease");
    drop(lease);

    wait_until(&runtime, |core| {
        item(core, "queue.pause.wait").status == QueueStatus::Cancelled
            && core.history.events_for_chat(&identity).is_ok_and(|events| {
                events
                    .iter()
                    .any(|event| event.kind == "chat.resident-pass-finished")
            })
    });

    let core = runtime.lock().expect("runtime lock");
    let refused = item(&core, "queue.pause.wait");
    assert_eq!(refused.status, QueueStatus::Cancelled);
    assert_eq!(refused.error, None, "a refusal is not a failure");
    assert_eq!(
        refused.result_sequence_start, None,
        "a refused pass committed no evidence of its own"
    );
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Paused);
    assert_eq!(record.pause_reason, Some(PauseReason::User));
    assert_eq!(record.pause_detail, None);
    assert_eq!(record.last_pass_outcome.as_deref(), Some("cancelled"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the refused pass never reached the pipeline"
    );

    let events = core.history.events_for_chat(&identity).expect("events");
    assert!(
        !events
            .iter()
            .any(|event| event.kind == "chat.resident-state-changed"
                && event.payload["cause"] == "pass_failed"),
        "a refusal must not pause the Resident again"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "chat.resident-state-changed")
            .count(),
        1,
        "only the pause the user asked for is recorded"
    );
    let finished = events
        .iter()
        .find(|event| event.kind == "chat.resident-pass-finished")
        .expect("pass-finished fact");
    assert_eq!(finished.payload["status"], "cancelled");
}

/// Pause is between passes: a pass that already entered the command path is
/// never refused by the authorization gate.
#[test]
fn a_pause_does_not_abort_a_pass_that_already_entered_the_command_path() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    admit(
        &runtime,
        &chat_id,
        "queue.inflight.1",
        QueueOrigin::Interval,
    );

    let (started, started_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let started = Mutex::new(started);
    let release_rx = Mutex::new(release_rx);
    runtime.install_test_pipeline(move |request| {
        started.lock().expect("started sender").send(()).ok();
        let _ = release_rx
            .lock()
            .expect("release receiver")
            .recv_timeout(Duration::from_secs(20));
        Ok(fixture_result(&request, "finished while paused"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the pass entered the pipeline");

    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.pause.inflight",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause an in-flight pass");
    release.send(()).expect("release the pass");

    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        item(core, "queue.inflight.1").status == QueueStatus::Completed
            && core.history.events_for_chat(&identity).is_ok_and(|events| {
                events
                    .iter()
                    .any(|event| event.kind == "chat.resident-pass-finished")
            })
    });

    let core = runtime.lock().expect("runtime lock");
    let finished = item(&core, "queue.inflight.1");
    assert_eq!(finished.status, QueueStatus::Completed);
    assert_eq!(
        finished.result_text.as_deref(),
        Some("finished while paused"),
        "a pause never aborts a pass that is already in flight"
    );
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.state,
        ResidentState::Paused,
        "the pass settles without lifting the pause"
    );
    assert_eq!(record.pause_reason, Some(PauseReason::User));
}

#[test]
fn a_provider_transport_failure_fails_the_item_and_pauses_at_the_retry_bound() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    runtime
        .command(command(
            "cmd.resident.create.limit-1",
            "new_resident",
            None,
            json!({
                "title": "Nightly triage",
                "workflowId": "workflow.simple-chat",
                "providerRetryLimit": 1
            }),
        ))
        .expect("create Resident");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    admit(
        &runtime,
        &chat_id,
        "queue.provider.1",
        QueueOrigin::Interval,
    );
    runtime.install_test_pipeline(|_request| {
        Err("the provider connection timed out before any answer".to_owned())
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        item(core, "queue.provider.1").status == QueueStatus::Failed
            && core.history.events_for_chat(&identity).is_ok_and(|events| {
                events
                    .iter()
                    .any(|event| event.kind == "chat.resident-pass-finished")
            })
    });

    let core = runtime.lock().expect("runtime lock");
    let failed = item(&core, "queue.provider.1");
    assert_eq!(failed.status, QueueStatus::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("connection timed out")),
        "{:?}",
        failed.error
    );
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Paused);
    assert_eq!(record.pause_reason, Some(PauseReason::ProviderFailure));
    assert_eq!(record.provider_failure_streak, 1);
    assert_eq!(record.last_pass_outcome.as_deref(), Some("failed"));

    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    let finished = events
        .iter()
        .find(|event| event.kind == "chat.resident-pass-finished")
        .expect("pass-finished fact");
    assert_eq!(finished.payload["status"], "failed");
    assert_eq!(finished.payload["hasResult"], false);
    let paused = events
        .iter()
        .find(|event| {
            event.kind == "chat.resident-state-changed" && event.payload["cause"] == "pass_failed"
        })
        .expect("the pause is audited");
    assert_eq!(paused.payload["reason"], "provider_failure");
}

#[test]
fn two_residents_run_one_pass_each_concurrently() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let first = created(&mut runtime);
    runtime
        .command(new_resident("cmd.resident.create.2"))
        .expect("second Resident");
    let second = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    admit(&runtime, &first, "queue.parallel.1", QueueOrigin::Interval);
    runtime
        .residents
        .admit(&NewQueueItem {
            item_id: "queue.parallel.2".into(),
            chat_id: second.clone(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            source_id: None,
            origin: QueueOrigin::Interval,
            group_key: None,
            prompt: "Second prompt".into(),
            payload: json!({}),
            prompt_id: None,
            idempotency_key: None,
            callback_url: None,
            created_at_epoch_ms: 1_000,
        })
        .expect("admit for the second Resident");

    // Both pass threads must reach the pipeline before either returns, so a
    // serialised dispatcher would never release the barrier.
    let barrier = Arc::new(std::sync::Barrier::new(2));
    runtime.install_test_pipeline(move |request| {
        barrier.wait();
        Ok(fixture_result(&request, "parallel answer"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    wait_until(&runtime, |core| {
        item(core, "queue.parallel.1").status == QueueStatus::Completed
            && item(core, "queue.parallel.2").status == QueueStatus::Completed
    });

    let core = runtime.lock().expect("runtime lock");
    for chat_id in [&first, &second] {
        let record = core
            .residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(record.state, ResidentState::Idle);
        assert_eq!(record.last_pass_outcome.as_deref(), Some("completed"));
    }
}

/// A failed pass result as the real pipeline reports it: the service commits
/// `execution.failed` with this status.
fn fixture_failure(
    request: &WorkflowExecutionRequestV1,
    status: WorkflowExecutionStatusV1,
    error: &str,
) -> WorkflowExecutionResultV1 {
    let mut result = fixture_result(request, "");
    result.assistant_text = None;
    result.status = status;
    result.error = Some(error.to_owned());
    result.model_turns = 0;
    result
}

#[test]
fn a_completed_pass_resets_the_provider_failure_streak() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    runtime
        .command(command(
            "cmd.resident.create.streak",
            "new_resident",
            None,
            json!({
                "title": "Nightly triage",
                "workflowId": "workflow.simple-chat",
                "providerRetryLimit": 2
            }),
        ))
        .expect("create Resident");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    for item_id in ["queue.streak.1", "queue.streak.2", "queue.streak.3"] {
        admit(&runtime, &chat_id, item_id, QueueOrigin::Interval);
    }

    // fail, succeed, fail: without the reset the third pass would be the
    // second consecutive provider failure and would pause.
    let calls = Arc::new(AtomicUsize::new(0));
    runtime.install_test_pipeline(move |request| match calls.fetch_add(1, Ordering::SeqCst) {
        1 => Ok(fixture_result(&request, "recovered")),
        _ => Ok(fixture_failure(
            &request,
            WorkflowExecutionStatusV1::OutcomeUncertain,
            "the provider returned an invalid response",
        )),
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let pass_finished = |core: &DesktopRuntime, item_id: &str| {
        core.history.events_for_chat(&identity).is_ok_and(|events| {
            events.iter().any(|event| {
                event.kind == "chat.resident-pass-finished" && event.payload["itemId"] == item_id
            })
        })
    };

    supervisor.tick().expect("first tick");
    wait_until(&runtime, |core| pass_finished(core, "queue.streak.1"));
    {
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(
            record.state,
            ResidentState::Idle,
            "one failure stays below the bound"
        );
        assert_eq!(record.provider_failure_streak, 1);
    }

    supervisor.tick().expect("second tick");
    wait_until(&runtime, |core| pass_finished(core, "queue.streak.2"));
    {
        let core = runtime.lock().expect("runtime lock");
        let record = core
            .residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row");
        assert_eq!(
            record.provider_failure_streak, 0,
            "a completed pass resets the streak"
        );
    }

    supervisor.tick().expect("third tick");
    wait_until(&runtime, |core| pass_finished(core, "queue.streak.3"));
    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.state,
        ResidentState::Idle,
        "the failure after a reset is the first of a new streak"
    );
    assert_eq!(record.provider_failure_streak, 1);
}

#[test]
fn two_interruptions_of_one_resident_commit_two_recovery_facts() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.crash.a", QueueOrigin::Interval);
    runtime
        .residents
        .claim_next(&chat_id, RESIDENT_BRANCH_ID, 1_000)
        .expect("claim")
        .expect("a pending item was claimed");

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.startup_recovery().expect("first recovery");

    // The user resumes, and a second interruption happens later.
    {
        let core = runtime.lock().expect("runtime lock");
        core.residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Idle,
                None,
                None,
                1_500,
            )
            .expect("resume");
    }
    {
        let core = runtime.lock().expect("runtime lock");
        admit(&core, &chat_id, "queue.crash.b", QueueOrigin::Interval);
        core.residents
            .claim_next(&chat_id, RESIDENT_BRANCH_ID, 2_000)
            .expect("claim")
            .expect("the second item was claimed");
    }
    supervisor.startup_recovery().expect("second recovery");

    let core = runtime.lock().expect("runtime lock");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    let recoveries = events
        .iter()
        .filter(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload["cause"] == "startup_recovery"
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recoveries.len(),
        2,
        "every interruption has its own audit fact"
    );
    assert_eq!(
        recoveries[0].payload["failedItemIds"],
        json!(["queue.crash.a"])
    );
    assert_eq!(
        recoveries[1].payload["failedItemIds"],
        json!(["queue.crash.b"])
    );
    assert_eq!(item(&core, "queue.crash.b").status, QueueStatus::Failed);
}

#[test]
fn a_pass_thread_that_cannot_start_settles_the_item_and_pauses_the_resident() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    admit(&runtime, &chat_id, "queue.spawn.1", QueueOrigin::Interval);
    runtime
        .residents
        .claim_next(&chat_id, RESIDENT_BRANCH_ID, 1_000)
        .expect("claim")
        .expect("a pending item was claimed");
    let record = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    let claimed = item(&runtime, "queue.spawn.1");
    assert_eq!(claimed.status, QueueStatus::Running);

    let runtime = Arc::new(Mutex::new(runtime));
    super::pass::settle_spawn_failure(
        &runtime,
        &record,
        &claimed,
        "Resource temporarily unavailable",
    );

    let core = runtime.lock().expect("runtime lock");
    let failed = item(&core, "queue.spawn.1");
    assert_eq!(failed.status, QueueStatus::Failed);
    assert_eq!(
        failed.error.as_deref(),
        Some("Resource temporarily unavailable")
    );
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Paused);
    assert_eq!(record.pause_reason, Some(PauseReason::Dependency));
    assert_eq!(record.last_pass_outcome.as_deref(), Some("failed"));

    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    let events = core.history.events_for_chat(&identity).expect("events");
    assert!(events.iter().any(|event| {
        event.kind == "chat.resident-pass-finished" && event.payload["status"] == "failed"
    }));
    assert!(events.iter().any(|event| {
        event.kind == "chat.resident-state-changed"
            && event.payload["cause"] == "pass_spawn_failed"
            && event.payload["reason"] == "dependency"
    }));
}

#[test]
fn a_committed_provider_failure_pauses_at_the_bound_despite_its_wording() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    runtime
        .command(command(
            "cmd.resident.create.wording",
            "new_resident",
            None,
            json!({
                "title": "Nightly triage",
                "workflowId": "workflow.simple-chat",
                "providerRetryLimit": 1
            }),
        ))
        .expect("create Resident");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    admit(&runtime, &chat_id, "queue.wording.1", QueueOrigin::Interval);
    runtime.install_test_pipeline(|request| {
        Ok(fixture_failure(
            &request,
            WorkflowExecutionStatusV1::OutcomeUncertain,
            "the provider returned an invalid response",
        ))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("dispatch tick");
    wait_until(&runtime, |core| {
        core.residents
            .load_resident(&chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .is_some_and(|record| record.state == ResidentState::Paused)
    });

    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.pause_reason,
        Some(PauseReason::ProviderFailure),
        "the committed status decides, not the word 'invalid'"
    );
    assert_eq!(record.provider_failure_streak, 1);
}

#[test]
fn a_due_interval_source_starts_exactly_one_pass_and_keeps_its_phase() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "tick answer")));
    let source_id = snapshot(&runtime, &chat_id).sources[0].source_id.clone();
    let due = aworkit_local_store::now_epoch_ms() - 1;
    runtime
        .residents
        .arm_interval(&source_id, due)
        .expect("arm the interval cursor into the past");

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("tick with a due interval source");
    let identity = StableId::parse(chat_id.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        core.history.events_for_chat(&identity).is_ok_and(|events| {
            events
                .iter()
                .any(|event| event.kind == "chat.resident-pass-finished")
        })
    });

    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Idle);
    let source = core
        .residents
        .list_sources(&chat_id, RESIDENT_BRANCH_ID)
        .expect("sources")
        .into_iter()
        .find(|source| source.source_id == source_id)
        .expect("interval source");
    assert_eq!(
        source.next_due_at_epoch_ms,
        Some(due + 60_000),
        "the fixed-rate phase survives the pass; it is not interval-after-completion"
    );
    assert!(source.last_fired_at_epoch_ms.is_some());
    let queue = core
        .residents
        .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
        .expect("queue");
    assert_eq!(
        queue.pending_count, 0,
        "the tick was dispatched, not stacked"
    );
    assert!(queue.running.is_none());

    let events = events(&core, &chat_id);
    let accepted = events
        .iter()
        .filter(|event| event.kind == "chat.resident-trigger-accepted")
        .collect::<Vec<_>>();
    assert_eq!(accepted.len(), 1, "exactly one accepted trigger");
    assert_eq!(accepted[0].payload["origin"], "interval");
    assert_eq!(accepted[0].payload["sourceId"], source_id.as_str());
    assert_eq!(accepted[0].payload["missedIntervals"], 1);
    assert_eq!(accepted[0].payload["catchUp"], false);
    assert_eq!(accepted[0].payload["dueAtEpochMs"], due);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "chat.resident-pass-started")
            .count(),
        1,
        "one tick, one pass"
    );
}

#[test]
fn resume_re_arms_interval_sources_so_a_pause_never_produces_a_burst() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    let source_id = snapshot(&runtime, &chat_id).sources[0].source_id.clone();
    // A cursor far in the past is exactly what a long pause leaves behind.
    runtime
        .residents
        .arm_interval(&source_id, 1_000)
        .expect("arm the interval cursor into the past");
    runtime
        .command(command(
            "cmd.resident.pause.armed",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause");

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("tick while paused");
    {
        let core = runtime.lock().expect("runtime lock");
        assert_eq!(
            core.residents
                .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
                .expect("queue")
                .pending_count,
            0,
            "a paused Resident never evaluates its timers"
        );
        assert_eq!(
            core.residents
                .list_sources(&chat_id, RESIDENT_BRANCH_ID)
                .expect("sources")
                .into_iter()
                .find(|source| source.source_id == source_id)
                .expect("interval source")
                .next_due_at_epoch_ms,
            Some(1_000),
            "pausing on its own does not touch the cursor"
        );
    }

    let before = aworkit_local_store::now_epoch_ms();
    {
        let mut core = runtime.lock().expect("runtime lock");
        core.command(command(
            "cmd.resident.resume.armed",
            "resident_resume",
            Some(&chat_id),
            json!({}),
        ))
        .expect("resume");
    }
    let after = aworkit_local_store::now_epoch_ms();
    let core = runtime.lock().expect("runtime lock");
    let cursor = core
        .residents
        .list_sources(&chat_id, RESIDENT_BRANCH_ID)
        .expect("sources")
        .into_iter()
        .find(|source| source.source_id == source_id)
        .expect("interval source")
        .next_due_at_epoch_ms
        .expect("a re-armed cursor");
    assert!(
        (before + 60_000..=after + 60_000).contains(&cursor),
        "resume arms one interval from now ({cursor} outside {before}..{after}), never a catch-up"
    );
    assert_eq!(
        core.residents
            .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending_count,
        0,
        "resuming alone admits nothing"
    );
}

/// Filesystem watch source: lifecycle, settling and failure behaviour.
///
/// Every burst is injected through the watcher's own channel, so what is tested
/// is the aggregator and the reconciliation rules rather than filesystem timing.
/// The single exception is the last test, which writes a real file and states
/// explicitly that it only waits for "eventually".
mod filesystem_watch {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use aworkit_local_store::{PauseReason, QueueStatus, ResidentState};
    use serde_json::json;
    use tempfile::TempDir;

    use super::super::sources::reconcile_watches;
    use super::super::sources::watch::WatchInput;
    use super::*;

    /// Serializes profile creation inside this module.
    ///
    /// Opening a profile migrates several SQLite databases, and bundled SQLite
    /// uses process-global static mutexes, so a burst of parallel creations
    /// becomes a lock convoy that can starve an unrelated test's pass deadline
    /// (the known "suite hangs under parallelism" residue behind task 147).
    /// Only creation is serialized; the tests themselves still run in parallel.
    static PROFILE_OPEN: Mutex<()> = Mutex::new(());

    /// Opens one desktop profile without joining a creation burst.
    fn profile() -> (TempDir, DesktopRuntime) {
        let _guard = PROFILE_OPEN
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        open()
    }

    /// Creates a Resident whose only source watches `root`.
    fn watch_resident(runtime: &mut DesktopRuntime, root: &Path) -> (String, String) {
        runtime
            .command(command(
                "cmd.resident.watch.create",
                "new_resident",
                None,
                json!({
                    "title": "Folder triage",
                    "workflowId": "workflow.simple-chat",
                    "sources": [{
                        "kind": "watch",
                        "config": {
                            "root": root.to_string_lossy(),
                            "settleMs": 400
                        },
                        "prompt": "Files changed:\n{paths}"
                    }]
                }),
            ))
            .expect("create watch Resident");
        let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
        let view = runtime
            .resident_snapshot(&chat_id)
            .expect("resident snapshot");
        assert_eq!(view.sources.len(), 1);
        assert_eq!(view.sources[0].kind, "watch");
        assert_eq!(
            view.sources[0].watching_since_epoch_ms, None,
            "nothing is watching before the first supervisor tick"
        );
        (chat_id, view.sources[0].source_id.clone())
    }

    fn queue(runtime: &Arc<Mutex<DesktopRuntime>>, chat_id: &str) -> ResidentSnapshotDto {
        snapshot(&runtime.lock().expect("runtime lock"), chat_id)
    }

    /// Sends synthetic events into the running watcher's channel.
    fn inject(runtime: &Arc<Mutex<DesktopRuntime>>, source_id: &str, events: &[(i64, &str, &str)]) {
        let sender = runtime
            .lock()
            .expect("runtime lock")
            .watchers
            .sender(source_id)
            .expect("a running watcher");
        for (at, kind, path) in events {
            sender
                .send(WatchInput::Event {
                    at_epoch_ms: *at,
                    kind: (*kind).into(),
                    path: (*path).into(),
                })
                .expect("inject a synthetic event");
        }
    }

    #[test]
    fn the_tick_starts_one_watcher_and_reports_its_watching_since() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));

        reconcile_watches(&runtime, 1_000).expect("first reconciliation");
        {
            let core = runtime.lock().expect("runtime lock");
            assert_eq!(core.watchers.len(), 1);
            assert!(core.watchers.sender(&source_id).is_some());
            let view = core.resident_snapshot(&chat_id).expect("snapshot");
            assert_eq!(
                view.sources[0].watching_since_epoch_ms,
                Some(1_000),
                "the in-memory registry reports when the window began"
            );
        }

        reconcile_watches(&runtime, 2_000).expect("second reconciliation");
        let core = runtime.lock().expect("runtime lock");
        assert_eq!(core.watchers.len(), 1, "never two watchers for one source");
        assert_eq!(
            core.resident_snapshot(&chat_id).expect("snapshot").sources[0].watching_since_epoch_ms,
            Some(1_000),
            "a healthy watcher is not restarted by a later tick"
        );
    }

    #[test]
    fn a_settled_burst_becomes_exactly_one_queued_item_with_its_paths() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        inject(
            &runtime,
            &source_id,
            &[
                (10_000, "modify", "notes.txt"),
                (10_100, "create", "src/main.rs"),
                (10_150, "modify", ".git/HEAD"),
            ],
        );
        // 200 ms of quiet is still inside the 400 ms settle window.
        reconcile_watches(&runtime, 10_300).expect("quiet period still open");
        assert_eq!(queue(&runtime, &chat_id).queue.pending_count, 0);

        reconcile_watches(&runtime, 10_500).expect("the burst settles");
        let view = queue(&runtime, &chat_id);
        assert_eq!(view.queue.pending_count, 1, "a burst is one pass");
        let item = &view.queue.pending[0];
        assert_eq!(item.origin, "watch");
        assert_eq!(item.source_id.as_deref(), Some(source_id.as_str()));
        assert_eq!(
            item.group_key.as_deref(),
            Some(format!("watch:{source_id}").as_str())
        );
        assert_eq!(item.status, "pending");
        assert_eq!(item.prompt_id, None);
        assert_eq!(item.payload["kind"], "watch");
        assert_eq!(
            item.payload["root"],
            json!(folder.path().to_string_lossy()),
            "the payload names the configured root"
        );
        assert_eq!(
            item.payload["paths"],
            json!(["notes.txt", "src/main.rs"]),
            "relative, de-duplicated and sorted, with the ignored path filtered"
        );
        assert_eq!(
            item.payload["events"],
            json!([
                {"kind": "modify", "path": "notes.txt"},
                {"kind": "create", "path": "src/main.rs"}
            ]),
            "events are sorted by path, then kind"
        );
        assert_eq!(item.prompt, "Files changed:\nnotes.txt\nsrc/main.rs");
        assert_eq!(item.created_at_epoch_ms, 10_500);

        let accepted = events(&runtime.lock().expect("runtime lock"), &chat_id)
            .into_iter()
            .filter(|event| event.kind == "chat.resident-trigger-accepted")
            .collect::<Vec<_>>();
        assert_eq!(accepted.len(), 1, "one accepted-trigger fact");
        assert_eq!(accepted[0].payload["origin"], "watch");
        assert_eq!(accepted[0].payload["residentId"], chat_id);
    }

    #[test]
    fn the_settled_burst_uses_the_resident_prompt_when_the_source_has_none() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        runtime
            .command(command(
                "cmd.resident.watch.standing",
                "new_resident",
                None,
                json!({
                    "title": "Folder triage",
                    "workflowId": "workflow.simple-chat",
                    "prompt": "Standing: {paths}",
                    "sources": [{
                        "kind": "watch",
                        "config": {
                            "root": folder.path().to_string_lossy(),
                            "settleMs": 400
                        }
                    }]
                }),
            ))
            .expect("create watch Resident with a standing prompt");
        let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
        let source_id = snapshot(&runtime, &chat_id).sources[0].source_id.clone();
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        // Editing the standing prompt after the watcher started must reach the
        // next admitted pass: the prompt is resolved at admission, not cached
        // with the watcher.
        runtime
            .lock()
            .expect("runtime lock")
            .command(command(
                "cmd.resident.watch.standing.edit",
                "resident_settings_update",
                Some(&chat_id),
                json!({"prompt": "Edited {source}: {paths}"}),
            ))
            .expect("edit the standing prompt");

        inject(&runtime, &source_id, &[(10_000, "modify", "notes.txt")]);
        reconcile_watches(&runtime, 10_400).expect("the burst settles");

        let view = queue(&runtime, &chat_id);
        assert_eq!(view.queue.pending_count, 1);
        assert_eq!(
            view.queue.pending[0].prompt, "Edited Folder triage: notes.txt",
            "the standing prompt renders {{source}} and {{paths}}"
        );
    }

    #[test]
    fn two_bursts_separated_by_the_settle_window_are_two_queue_items() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        inject(&runtime, &source_id, &[(10_000, "modify", "a.txt")]);
        reconcile_watches(&runtime, 10_400).expect("first burst settles");
        let first = queue(&runtime, &chat_id).queue.pending[0].item_id.clone();

        // The first item leaves the queue as a running pass before the second
        // burst settles; that is what makes the two bursts two items instead of
        // one merged item (a pending watch item is always superseded, never
        // stacked — the merge rule below).
        runtime
            .lock()
            .expect("runtime lock")
            .residents
            .claim_next(&chat_id, RESIDENT_BRANCH_ID, 11_000)
            .expect("claim")
            .expect("the first item is claimable");

        inject(&runtime, &source_id, &[(20_000, "modify", "b.txt")]);
        reconcile_watches(&runtime, 20_400).expect("second burst settles");

        let view = queue(&runtime, &chat_id);
        assert_eq!(view.queue.pending_count, 1);
        assert_eq!(view.queue.pending[0].payload["paths"], json!(["b.txt"]));
        let running = view.queue.running.expect("the first item is running");
        assert_eq!(running.item_id, first);
        assert_eq!(running.payload["paths"], json!(["a.txt"]));
        assert_ne!(
            view.queue.pending[0].item_id, first,
            "two bursts never share one item identity"
        );
    }

    #[test]
    fn a_burst_during_a_running_pass_merges_into_the_one_pending_item() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        inject(&runtime, &source_id, &[(10_000, "modify", "a.txt")]);
        reconcile_watches(&runtime, 10_400).expect("first burst settles");
        let first = queue(&runtime, &chat_id).queue.pending[0].item_id.clone();

        // A pass is now in flight; the Resident is `running`.
        runtime
            .lock()
            .expect("runtime lock")
            .residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Running,
                None,
                None,
                11_000,
            )
            .expect("running");

        inject(
            &runtime,
            &source_id,
            &[(20_000, "modify", "b.txt"), (20_000, "create", "c.txt")],
        );
        reconcile_watches(&runtime, 20_400).expect("second burst settles");

        let view = queue(&runtime, &chat_id);
        assert_eq!(
            view.queue.pending_count, 1,
            "a burst during a pass never stacks a second watch item"
        );
        let mut merged = view.queue.pending[0].payload["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .map(|path| path.as_str().expect("a path").to_owned())
            .collect::<Vec<_>>();
        merged.sort();
        assert_eq!(
            merged,
            vec!["a.txt".to_owned(), "b.txt".to_owned(), "c.txt".to_owned()],
            "the store merges the earlier path union into the new payload"
        );
        assert_eq!(
            runtime
                .lock()
                .expect("runtime lock")
                .residents
                .get_item(&first)
                .expect("queue row")
                .expect("queue row")
                .status,
            QueueStatus::Superseded
        );
    }

    #[test]
    fn a_burst_of_only_ignored_paths_never_becomes_a_pass() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        inject(
            &runtime,
            &source_id,
            &[
                (10_000, "modify", ".git/HEAD"),
                (10_000, "create", "node_modules/pkg/index.js"),
                (10_000, "create", "scratch.tmp"),
                (10_000, "create", ".DS_Store"),
            ],
        );
        reconcile_watches(&runtime, 20_000).expect("settle");
        assert_eq!(queue(&runtime, &chat_id).queue.pending_count, 0);
    }

    #[test]
    fn a_full_queue_drops_the_batch_and_never_retries_it() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        for index in 0..100 {
            admit(
                &runtime,
                &chat_id,
                &format!("queue.watch.filler.{index}"),
                QueueOrigin::Manual,
            );
        }
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        inject(&runtime, &source_id, &[(10_000, "modify", "a.txt")]);
        reconcile_watches(&runtime, 10_400).expect("a full queue is not an error");
        let view = queue(&runtime, &chat_id);
        assert_eq!(view.queue.pending_count, 100);
        assert!(
            view.queue.pending.iter().all(|item| item.origin != "watch"),
            "the refused batch is dropped, never queued"
        );

        // A later tick must not retry the same batch; the aggregator already
        // handed it out, so there is nothing left to admit.
        reconcile_watches(&runtime, 30_000).expect("later tick");
        assert_eq!(queue(&runtime, &chat_id).queue.pending_count, 100);
    }

    #[test]
    fn a_watcher_error_pauses_the_resident_with_dependency_and_stops_the_watcher() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        {
            let sender = runtime
                .lock()
                .expect("runtime lock")
                .watchers
                .sender(&source_id)
                .expect("a running watcher");
            sender
                .send(WatchInput::Error {
                    detail: "inotify watch limit reached".into(),
                })
                .expect("inject a watcher error");
        }
        reconcile_watches(&runtime, 10_250).expect("the error is handled");

        let core = runtime.lock().expect("runtime lock");
        assert_eq!(core.watchers.len(), 0, "the failed watcher is stopped");
        assert_eq!(
            core.resident_snapshot(&chat_id).expect("snapshot").sources[0].watching_since_epoch_ms,
            None
        );
        let record = record_of(&core, &chat_id);
        assert_eq!(record.state, ResidentState::Paused);
        assert_eq!(record.pause_reason, Some(PauseReason::Dependency));
        let detail = record.pause_detail.expect("a human-readable detail");
        assert!(detail.contains("inotify watch limit reached"), "{detail}");
        let state_changes = events(&core, &chat_id)
            .into_iter()
            .filter(|event| event.kind == "chat.resident-state-changed")
            .filter(|event| event.payload["cause"] == "watch_error")
            .collect::<Vec<_>>();
        assert_eq!(state_changes.len(), 1);
        assert_eq!(state_changes[0].payload["reason"], "dependency");
        assert_eq!(state_changes[0].payload["sourceId"], source_id);
    }

    fn record_of(runtime: &DesktopRuntime, chat_id: &str) -> aworkit_local_store::ResidentRecord {
        runtime
            .residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row")
    }

    #[test]
    fn a_missing_root_pauses_with_dependency_once_and_arms_nothing() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let missing = folder.path().join("gone");
        let (chat_id, _source_id) = watch_resident(&mut runtime, &missing);
        let runtime = Arc::new(Mutex::new(runtime));

        reconcile_watches(&runtime, 10_000).expect("a missing root is handled");
        {
            let core = runtime.lock().expect("runtime lock");
            assert_eq!(core.watchers.len(), 0);
            let record = record_of(&core, &chat_id);
            assert_eq!(record.state, ResidentState::Paused);
            assert_eq!(record.pause_reason, Some(PauseReason::Dependency));
            assert!(
                record
                    .pause_detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("is not available")),
                "the detail names the missing root"
            );
        }

        // The pause removes the Resident from the desired set, so no later tick
        // retries the root and no second audit fact is written.
        reconcile_watches(&runtime, 11_000).expect("no retry loop");
        let core = runtime.lock().expect("runtime lock");
        assert_eq!(core.watchers.len(), 0);
        assert_eq!(
            events(&core, &chat_id)
                .into_iter()
                .filter(|event| event.kind == "chat.resident-state-changed")
                .count(),
            1,
            "one pause fact, never one per tick"
        );
    }

    #[test]
    fn pause_stops_watchers_and_resume_re_arms_them() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, _source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 1);

        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.pause",
                "resident_pause",
                Some(&chat_id),
                json!({}),
            ))
            .expect("pause");
        {
            let core = runtime.lock().expect("lock");
            assert_eq!(core.watchers.len(), 0, "pause stops the watcher at once");
            assert_eq!(
                core.resident_snapshot(&chat_id).expect("snapshot").sources[0]
                    .watching_since_epoch_ms,
                None
            );
        }

        // A tick while paused pulls nothing back.
        reconcile_watches(&runtime, 11_000).expect("paused tick");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 0);

        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.resume",
                "resident_resume",
                Some(&chat_id),
                json!({}),
            ))
            .expect("resume");
        reconcile_watches(&runtime, 12_000).expect("resume re-arms");
        let core = runtime.lock().expect("lock");
        assert_eq!(core.watchers.len(), 1);
        assert_eq!(
            core.resident_snapshot(&chat_id).expect("snapshot").sources[0].watching_since_epoch_ms,
            Some(12_000),
            "resume begins a new watching window"
        );
    }

    #[test]
    fn disabling_or_deleting_a_source_stops_its_watcher() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 1);

        let config = json!({"root": folder.path().to_string_lossy(), "settleMs": 400});
        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.disable",
                "resident_source_upsert",
                Some(&chat_id),
                json!({"sourceId": source_id, "kind": "watch", "config": config, "enabled": false}),
            ))
            .expect("disable the source");
        reconcile_watches(&runtime, 11_000).expect("a disabled source is stopped");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 0);

        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.enable",
                "resident_source_upsert",
                Some(&chat_id),
                json!({"sourceId": source_id, "kind": "watch", "config": config, "enabled": true}),
            ))
            .expect("enable the source");
        reconcile_watches(&runtime, 12_000).expect("an enabled source is armed");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 1);

        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.delete",
                "resident_source_delete",
                Some(&chat_id),
                json!({"sourceId": source_id}),
            ))
            .expect("delete the source");
        reconcile_watches(&runtime, 13_000).expect("a deleted source is stopped");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 0);
    }

    #[test]
    fn editing_a_source_restarts_its_watcher() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        runtime
            .lock()
            .expect("lock")
            .command(command(
                "cmd.resident.watch.edit",
                "resident_source_upsert",
                Some(&chat_id),
                json!({
                    "sourceId": source_id,
                    "kind": "watch",
                    "config": {"root": folder.path().to_string_lossy(), "settleMs": 900}
                }),
            ))
            .expect("edit the source");
        reconcile_watches(&runtime, 20_000).expect("the edited source restarts");

        let core = runtime.lock().expect("lock");
        assert_eq!(core.watchers.len(), 1, "still exactly one watcher");
        assert_eq!(
            core.resident_snapshot(&chat_id).expect("snapshot").sources[0].watching_since_epoch_ms,
            Some(20_000),
            "the old watcher is replaced by a new watching window"
        );
    }

    #[test]
    fn a_completed_resident_keeps_no_watcher() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, _source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, 10_000).expect("start the watcher");

        runtime
            .lock()
            .expect("lock")
            .residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Completed,
                None,
                None,
                11_000,
            )
            .expect("complete");
        reconcile_watches(&runtime, 12_000).expect("completion stops the watcher");
        assert_eq!(runtime.lock().expect("lock").watchers.len(), 0);
    }

    /// The one test that touches the real filesystem.
    ///
    /// It asserts only "eventually": a write must become one queued pass with
    /// that path. The 20 s deadline is a test hang guard, not a product bound,
    /// so a slow machine cannot fail it.
    #[test]
    fn an_edited_file_becomes_one_queued_pass() {
        let (_profile, mut runtime) = profile();
        let folder = TempDir::new().expect("watched folder");
        let (chat_id, _source_id) = watch_resident(&mut runtime, folder.path());
        let runtime = Arc::new(Mutex::new(runtime));
        reconcile_watches(&runtime, aworkit_local_store::now_epoch_ms())
            .expect("start the watcher");

        std::fs::write(folder.path().join("notes.txt"), b"hello").expect("write a file");

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            reconcile_watches(&runtime, aworkit_local_store::now_epoch_ms()).expect("reconcile");
            let view = queue(&runtime, &chat_id);
            if view.queue.pending_count > 0 {
                assert_eq!(view.queue.pending_count, 1, "one settle window, one pass");
                assert_eq!(view.queue.pending[0].payload["paths"], json!(["notes.txt"]));
                assert!(
                    view.queue.pending[0].prompt.contains("notes.txt"),
                    "{}",
                    view.queue.pending[0].prompt
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the OS watcher never reported the edit"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

// ---------------------------------------------------------------------------
// Daily budget, per-model pricing and accrual
// ---------------------------------------------------------------------------
mod budget {
    use super::super::budget as accounting;
    use super::*;

    /// Prices the one configured model and returns its id.
    ///
    /// Prices are US dollars per million tokens, so one million tokens at a
    /// price of `input` costs exactly `input` US dollars.
    fn price_the_model(runtime: &mut DesktopRuntime, input: f64, output: f64) -> String {
        let mut settings = runtime.documents.settings().clone();
        let model = settings
            .providers
            .iter_mut()
            .flat_map(|provider| provider.models.iter_mut())
            .next()
            .expect("the configured provider has a model");
        model.input_usd_per_million = Some(input);
        model.output_usd_per_million = Some(output);
        let model_id = model.id.clone();
        let version = runtime.documents.settings_version();
        runtime
            .documents
            .save_settings(version, settings)
            .expect("save model prices");
        model_id
    }

    /// Commits facts to the Resident's canonical stream.
    fn commit(
        runtime: &DesktopRuntime,
        chat_id: &str,
        label: &str,
        facts: Vec<(&'static str, serde_json::Value)>,
    ) {
        let history = runtime.history.for_chat(chat_id).expect("bound history");
        let head = history.head().expect("head");
        let command_id = format!("test.resident.budget.{label}");
        let fingerprint = canonical_hash(&json!({"commandId": command_id, "facts": &facts}))
            .expect("fingerprint");
        history
            .append(&command_id, &fingerprint, head, facts)
            .expect("commit budget evidence");
    }

    /// The model span a usage row belongs to, opened before the row is committed.
    fn model_span_id(input_tokens: u64) -> String {
        format!("span.model.budget.fixture.{input_tokens}")
    }

    fn usage_facts(
        model_id: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Vec<(&'static str, serde_json::Value)> {
        let span_id = model_span_id(input_tokens);
        vec![
            (
                "span.started",
                json!({
                    "schemaVersion": 1,
                    "requestId": "request.budget.fixture",
                    "runId": "run.budget.fixture",
                    "spanId": span_id,
                    "parentSpanId": Value::Null,
                    "spanKind": "model_call",
                    "semanticRole": "model_call",
                    "title": "Model call 1",
                    "status": "running",
                    "createdAt": "fixture",
                    "hasInput": false,
                    "input": Value::Null,
                    "turn": 1,
                    "modelId": model_id,
                }),
            ),
            (
                "span.usage",
                json!({
                    "schemaVersion": 1,
                    "requestId": "request.budget.fixture",
                    "runId": "run.budget.fixture",
                    "spanId": span_id,
                    "inputTokens": input_tokens,
                    "outputTokens": output_tokens,
                    "modelId": model_id,
                    "createdAt": "fixture",
                }),
            ),
        ]
    }

    fn record(runtime: &DesktopRuntime, chat_id: &str) -> aworkit_local_store::ResidentRecord {
        runtime
            .residents
            .load_resident(chat_id, RESIDENT_BRANCH_ID)
            .expect("resident row")
            .expect("resident row")
    }

    fn usage(runtime: &DesktopRuntime, chat_id: &str) -> aworkit_local_store::ResidentUsage {
        runtime
            .residents
            .usage_for_day(
                chat_id,
                RESIDENT_BRANCH_ID,
                &super::super::commands::local_day(),
            )
            .expect("usage row")
            .expect("usage row")
    }

    /// Runs one supervisor tick and returns the runtime with today's accrual.
    ///
    /// The supervisor owns a thread handle and an `Arc`, so the runtime is
    /// handed back after the tick instead of borrowed.
    fn tick(
        runtime: DesktopRuntime,
        chat_id: &str,
    ) -> (DesktopRuntime, aworkit_local_store::ResidentUsage) {
        let shared = Arc::new(Mutex::new(runtime));
        let supervisor = ResidentSupervisor::new(Arc::clone(&shared));
        supervisor.tick().expect("dispatch tick");
        drop(supervisor);
        let usage = {
            let core = shared.lock().expect("runtime lock");
            usage(&core, &chat_id)
        };
        let runtime = Arc::try_unwrap(shared)
            .ok()
            .expect("the tick released its runtime handle")
            .into_inner()
            .expect("runtime lock");
        (runtime, usage)
    }

    #[test]
    fn prices_model_usage_exactly_once_and_counts_a_manual_pass() {
        let (_root, mut runtime) = open();
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        let model_id = price_the_model(&mut runtime, 3.0, 15.0);

        // One queued pass' model call and one manual composer pass. Both are
        // ordinary committed evidence, so both are counted by the same scan.
        commit(&runtime, &chat_id, "manual", {
            let mut facts = usage_facts(&model_id, 1_000, 200);
            facts.push(("message.user", json!({"body": "manual pass"})));
            facts
        });

        // Two ticks must price the window once, not twice.
        let (runtime, first) = tick(runtime, &chat_id);
        let (runtime, second) = tick(runtime, &chat_id);
        // 1,000 × $3/1M + 200 × $15/1M = 3,000 + 3,000 micro-dollars.
        assert_eq!(first.model_micros, 6_000);
        assert_eq!(second, first);
        assert_eq!(second.passes, 1, "the manual pass is counted");
        assert!(!record(&runtime, &chat_id).unpriced_usage);

        let view = snapshot(&runtime, &chat_id);
        assert_eq!(view.usage_today.total_micros, 6_000);
        assert_eq!(view.usage_today.budget_micros, Some(2_500_000));
        assert_eq!(view.usage_today.remaining_micros, Some(2_494_000));
        assert!(!view.unpriced);
    }

    #[test]
    fn a_model_without_a_complete_price_pair_is_unpriced_not_free() {
        let (_root, mut runtime) = open();
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        // Only half a pair: this model must never be priced from it.
        let mut settings = runtime.documents.settings().clone();
        let model = settings
            .providers
            .iter_mut()
            .flat_map(|provider| provider.models.iter_mut())
            .next()
            .expect("model");
        model.input_usd_per_million = Some(3.0);
        model.output_usd_per_million = None;
        let model_id = model.id.clone();
        let version = runtime.documents.settings_version();
        runtime
            .documents
            .save_settings(version, settings)
            .expect("save a half price");

        commit(
            &runtime,
            &chat_id,
            "unpriced",
            usage_facts(&model_id, 1_000_000, 0),
        );
        let (runtime, usage) = tick(runtime, &chat_id);
        assert_eq!(usage.model_micros, 0, "no invented price");
        assert_eq!(usage.passes, 0);
        assert!(
            record(&runtime, &chat_id).unpriced_usage,
            "the day is honestly marked unpriced"
        );
        let view = snapshot(&runtime, &chat_id);
        assert!(view.unpriced);
    }

    #[test]
    fn the_eighty_percent_warning_is_appended_once_and_dispatch_still_runs() {
        let (_root, mut runtime) = open();
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        // $2.00 of a $2.50 ceiling is exactly 80%.
        let model_id = price_the_model(&mut runtime, 2.0, 2.0);
        commit(
            &runtime,
            &chat_id,
            "warning",
            usage_facts(&model_id, 1_000_000, 0),
        );

        let (runtime, _) = tick(runtime, &chat_id);
        let (runtime, _) = tick(runtime, &chat_id);

        let events = events(&runtime, &chat_id);
        let warnings = events
            .iter()
            .filter(|event| event.kind == "chat.resident-budget-warning")
            .collect::<Vec<_>>();
        assert_eq!(warnings.len(), 1, "once per local day");
        assert_eq!(warnings[0].payload["spentMicros"], 2_000_000);
        assert_eq!(warnings[0].payload["budgetMicros"], 2_500_000);
        assert_eq!(warnings[0].payload["percent"], 80);
        assert_eq!(
            record(&runtime, &chat_id).state,
            ResidentState::Idle,
            "a warning never pauses dispatch"
        );
        assert!(
            !events
                .iter()
                .any(|event| event.kind == "chat.resident-state-changed"
                    && event.payload["reason"] == "budget")
        );
    }

    #[test]
    fn the_ceiling_pauses_before_dispatch_and_leaves_the_queue_intact() {
        let (_root, mut runtime) = open();
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        admit(&runtime, &chat_id, "queue.budget.1", QueueOrigin::Interval);
        admit(&runtime, &chat_id, "queue.budget.2", QueueOrigin::Api);
        // $2.50 at $2.50 per million input tokens reaches the ceiling exactly.
        let model_id = price_the_model(&mut runtime, 2.5, 2.5);
        commit(
            &runtime,
            &chat_id,
            "ceiling",
            usage_facts(&model_id, 1_000_000, 0),
        );

        let (runtime, _) = tick(runtime, &chat_id);

        let paused = record(&runtime, &chat_id);
        assert_eq!(paused.state, ResidentState::Paused);
        assert_eq!(paused.pause_reason, Some(PauseReason::Budget));
        assert!(
            paused
                .pause_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("daily ceiling")),
            "the pause explains itself"
        );
        assert_eq!(
            item(&runtime, "queue.budget.1").status,
            QueueStatus::Pending,
            "the queue is preserved"
        );
        assert_eq!(
            item(&runtime, "queue.budget.2").status,
            QueueStatus::Pending
        );
        let events = events(&runtime, &chat_id);
        assert!(
            !events
                .iter()
                .any(|event| event.kind == "chat.resident-pass-started"),
            "nothing is dispatched at the ceiling"
        );
        let changed = events
            .iter()
            .find(|event| event.kind == "chat.resident-state-changed")
            .expect("state change");
        assert_eq!(changed.payload["reason"], "budget");
        assert_eq!(changed.payload["spentMicros"], 2_500_000);
        assert_eq!(changed.payload["budgetMicros"], 2_500_000);
        assert_eq!(changed.payload["queueDepth"], 2);
        assert_eq!(changed.payload["passCancelled"], false);
    }

    #[test]
    fn a_restart_never_prices_the_same_usage_again() {
        let root = TempDir::new().expect("temporary profile");
        let credentials = Arc::new(MemoryCredentialStore::default());
        let mut runtime =
            DesktopRuntime::open_with_credential_store(root.path(), credentials.clone())
                .expect("desktop runtime");
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        let model_id = price_the_model(&mut runtime, 3.0, 15.0);
        commit(
            &runtime,
            &chat_id,
            "restart",
            usage_facts(&model_id, 1_000, 0),
        );
        let (runtime, before) = tick(runtime, &chat_id);
        assert_eq!(before.model_micros, 3_000);
        drop(runtime);

        // The cursor is durable, so a restart prices the same evidence zero
        // more times; a crash between the read and the write is the same case.
        let runtime = DesktopRuntime::open_with_credential_store(root.path(), credentials)
            .expect("reopened runtime");
        let (runtime, after) = tick(runtime, &chat_id);
        assert_eq!(after, before);
        assert_eq!(
            after.passes, 0,
            "the pass is counted once, before the restart"
        );
        drop(runtime);
    }

    #[test]
    fn a_budget_pause_refuses_resume_until_the_budget_is_raised() {
        let (_root, mut runtime) = open();
        configure(&mut runtime);
        let chat_id = created(&mut runtime);
        let model_id = price_the_model(&mut runtime, 2.5, 2.5);
        commit(
            &runtime,
            &chat_id,
            "resume",
            usage_facts(&model_id, 1_000_000, 0),
        );
        let (mut runtime, _) = tick(runtime, &chat_id);
        assert_eq!(
            record(&runtime, &chat_id).pause_reason,
            Some(PauseReason::Budget)
        );

        let refused = runtime
            .command(command(
                "cmd.resident.budget.resume",
                "resident_resume",
                Some(&chat_id),
                json!({}),
            ))
            .expect_err("resume is refused while the ceiling is exceeded");
        assert!(
            refused.contains("still exhausted"),
            "the refusal names the reason: {refused}"
        );

        runtime
            .command(command(
                "cmd.resident.budget.raise",
                "resident_settings_update",
                Some(&chat_id),
                json!({"dailyBudgetUsdPerDay": 10.0}),
            ))
            .expect("raise the budget");
        runtime
            .command(command(
                "cmd.resident.budget.resume.after-raise",
                "resident_resume",
                Some(&chat_id),
                json!({}),
            ))
            .expect("resume after raising the budget");
        assert_eq!(record(&runtime, &chat_id).state, ResidentState::Idle);
    }

    #[test]
    fn pricing_arithmetic_reports_the_model_pair_it_used() {
        let price = accounting::ModelPrice {
            input_usd_per_million: 3.0,
            output_usd_per_million: 15.0,
        };
        // Cache tokens arrive inside inputTokens, so they are priced as input.
        assert_eq!(
            accounting::model_micros(price, 1_000_000, 0),
            3_000_000,
            "one million input tokens cost the input price in micro-dollars"
        );
        assert_eq!(accounting::model_micros(price, 0, 1_000_000), 15_000_000);
        assert_eq!(accounting::model_micros(price, 1_000, 200), 3_000 + 3_000);
        assert_eq!(accounting::model_micros(price, 0, 0), 0);
    }
}

/// A wait-terminated workflow a Resident can run unattended, optionally gated by
/// an approval node between the Agent and its output.
fn resident_wait_workflow(name: &str, approval: bool) -> Value {
    let mut nodes = vec![
        json!({"id": "input.1", "label": "Input", "type": "input"}),
        json!({"id": "agent.1", "label": "Agent", "type": "agent",
               "configuration": {"modelTierId": "tier:balanced", "toolIds": []}}),
        json!({"id": "output.1", "label": "Output", "type": "output"}),
        json!({"id": "wait.1", "label": "Wait for input", "type": "wait"}),
    ];
    let mut edges = vec![
        json!({"id": "input-agent", "source": "input.1", "target": "agent.1"}),
        json!({"id": "output-wait", "source": "output.1", "target": "wait.1"}),
    ];
    if approval {
        nodes.push(
            json!({"id": "approval.1", "label": "Review the plan", "type": "approval",
                          "configuration": {"title": "Continue?"}}),
        );
        edges.push(json!({"id": "agent-approval", "source": "agent.1", "target": "approval.1"}));
        edges.push(json!({"id": "approval-output", "source": "approval.1", "target": "output.1"}));
    } else {
        edges.push(json!({"id": "agent-output", "source": "agent.1", "target": "output.1"}));
    }
    json!({"schemaVersion": 1, "name": name, "nodes": nodes, "edges": edges})
}

/// The same workflow with a question tool bound to its Agent.
fn resident_question_workflow(name: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "name": name,
        "nodes": [
            {"id": "input.1", "label": "Input", "type": "input"},
            {"id": "agent.1", "label": "Agent", "type": "agent",
             "configuration": {"modelTierId": "tier:balanced",
                               "toolIds": ["tool.ask_user", "tool.todo"]}},
            {"id": "output.1", "label": "Output", "type": "output"},
            {"id": "wait.1", "label": "Wait for input", "type": "wait"}
        ],
        "edges": [
            {"id": "input-agent", "source": "input.1", "target": "agent.1"},
            {"id": "agent-output", "source": "agent.1", "target": "output.1"},
            {"id": "output-wait", "source": "output.1", "target": "wait.1"}
        ]
    })
}

#[test]
fn a_resident_refuses_an_approval_node_added_after_it_was_created() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let saved = runtime
        .workflow_save_as(WorkflowSaveAsInput {
            command_id: "cmd.workflow.resident-guard".into(),
            name: "Resident guard".into(),
            document: resident_wait_workflow("Resident guard", false),
        })
        .expect("save the approval-free workflow");
    runtime
        .command(command(
            "cmd.resident.guard",
            "new_resident",
            None,
            json!({"title": "Guarded Resident", "workflowId": saved.workflow_id}),
        ))
        .expect("create a Resident on an approval-free workflow");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;

    // The saved workflow gains an approval gate after the Resident exists. The
    // same document stays valid for a Chat, so only the Resident refuses it.
    let version = runtime
        .documents
        .workflow_snapshot_for(&saved.workflow_id)
        .version;
    let mut edited = resident_wait_workflow("Resident guard", true);
    edited["id"] = Value::String(saved.workflow_id.clone());
    runtime
        .documents
        .save_workflow_document(&saved.workflow_id, version, edited)
        .expect("edit the workflow into an approval gate");

    let ran = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&ran);
    runtime.install_test_pipeline(move |request| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(fixture_result(&request, "the pass should not run"))
    });

    // A Chat using the same edited workflow still starts and runs.
    runtime
        .command(UiCommandInput {
            schema_version: 1,
            command_id: "chat.approval-guard".into(),
            expected_version: runtime.history.head().expect("head"),
            action: "new_chat".into(),
            target_id: None,
            payload: json!({}),
        })
        .expect("open a new Chat");
    let chat_version = runtime.snapshot(u64::MAX).expect("snapshot").version;
    let mut started = command(
        "cmd.chat.approval-guard",
        "start",
        None,
        json!({
            "workflowId": saved.workflow_id,
            "input": "Run the guarded workflow.",
            "attachments": []
        }),
    );
    started.expected_version = chat_version;
    runtime
        .command(started)
        .expect("a Chat may run a workflow with an approval node");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the Chat reached the pipeline"
    );

    // The Resident's next pass refuses before anything freezes and pauses with
    // the configuration reason, naming the node a user has to remove.
    admit(&runtime, &chat_id, "queue.guard.1", QueueOrigin::Interval);
    let runtime = Arc::new(Mutex::new(runtime));
    ResidentSupervisor::new(Arc::clone(&runtime))
        .tick()
        .expect("dispatch tick");
    wait_until(&runtime, |core| {
        item(core, "queue.guard.1").status == QueueStatus::Failed
            && core
                .residents
                .load_resident(&chat_id, RESIDENT_BRANCH_ID)
                .is_ok_and(|record| {
                    record.is_some_and(|record| record.state == ResidentState::Paused)
                })
    });
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the refused pass never reached the pipeline"
    );
    let core = runtime.lock().expect("runtime lock");
    let failed = item(&core, "queue.guard.1");
    let error = failed.error.expect("the refusal is recorded");
    assert!(error.contains("approval node"), "{error}");
    assert!(error.contains("Review the plan"), "{error}");
    assert!(error.contains("approval.1"), "{error}");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Paused);
    assert_eq!(record.pause_reason, Some(PauseReason::Configuration));
    assert!(
        record
            .pause_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Review the plan")),
        "{:?}",
        record.pause_detail
    );
}

#[test]
fn a_resident_is_offered_no_question_tool_while_a_chat_still_is() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let saved = runtime
        .workflow_save_as(WorkflowSaveAsInput {
            command_id: "cmd.workflow.resident-tools".into(),
            name: "Resident tools".into(),
            document: resident_question_workflow("Resident tools"),
        })
        .expect("save the question workflow");
    runtime
        .command(command(
            "cmd.resident.tools",
            "new_resident",
            None,
            json!({"title": "Tooled Resident", "workflowId": saved.workflow_id}),
        ))
        .expect("create the Resident");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;

    let offered = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen = Arc::clone(&offered);
    runtime.install_test_pipeline(move |request| {
        seen.lock().expect("offered tools").push(
            request
                .tools
                .iter()
                .map(|t| t.capability_id.clone())
                .collect(),
        );
        Ok(fixture_result(&request, "resident answer"))
    });

    admit(&runtime, &chat_id, "queue.tools.1", QueueOrigin::Manual);
    let runtime = Arc::new(Mutex::new(runtime));
    ResidentSupervisor::new(Arc::clone(&runtime))
        .tick()
        .expect("dispatch tick");
    wait_until(&runtime, |core| {
        item(core, "queue.tools.1").status == QueueStatus::Completed
    });
    {
        let resident_tools = offered.lock().expect("offered tools")[0].clone();
        assert!(
            !resident_tools.iter().any(|id| id == "tool.ask_user"),
            "a Resident is never offered a question tool: {resident_tools:?}"
        );
        assert!(
            resident_tools.iter().any(|id| id == "tool.todo"),
            "the rest of the frozen set is untouched: {resident_tools:?}"
        );
    }

    // The same workflow still offers the question tool to an ordinary Chat.
    let mut core = runtime.lock().expect("runtime lock");
    let head = core.history.head().expect("head");
    core.command(UiCommandInput {
        schema_version: 1,
        command_id: "chat.question-tools".into(),
        expected_version: head,
        action: "new_chat".into(),
        target_id: None,
        payload: json!({}),
    })
    .expect("open a new Chat");
    let version = core.snapshot(u64::MAX).expect("snapshot").version;
    let mut started = command(
        "cmd.chat.question-tools",
        "start",
        None,
        json!({
            "workflowId": saved.workflow_id,
            "input": "Ask me which release channel to target.",
            "attachments": []
        }),
    );
    started.expected_version = version;
    core.command(started).expect("the Chat starts");
    let entries = offered.lock().expect("offered tools");
    assert_eq!(entries.len(), 2, "the Chat pass reached the pipeline");
    assert!(
        entries[1].iter().any(|id| id == "tool.ask_user"),
        "a Chat keeps the question tool: {:?}",
        entries[1]
    );
}

/// Run now admits one manual queue item and the supervisor is what runs it.
#[test]
fn run_now_queues_a_manual_item_that_the_supervisor_then_runs() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = created(&mut runtime);
    // A standing prompt is what a manual click asks when it names nothing; the
    // source template belongs to its own timer.
    runtime
        .command(command(
            "cmd.resident.run-now.prompt",
            "resident_settings_update",
            Some(&chat_id),
            json!({"prompt": "Triage the overnight queue."}),
        ))
        .expect("set the standing prompt");
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "run now answer")));

    let receipt = runtime
        .command(command(
            "cmd.resident.run-now",
            "resident_run_now",
            Some(&chat_id),
            json!({}),
        ))
        .expect("run now");
    assert!(receipt.accepted);

    // The prompt came from the Resident's standing prompt, and the row is an
    // ordinary manual queue item: nothing has been dispatched yet.
    let queue = runtime
        .residents
        .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
        .expect("queue");
    assert_eq!(queue.pending_count, 1);
    assert!(
        queue.running.is_none(),
        "Run now never dispatches a pass itself"
    );
    let pending = queue.pending[0].clone();
    assert_eq!(pending.origin, QueueOrigin::Manual);
    assert_eq!(
        pending.group_key.as_deref(),
        Some(format!("manual:{chat_id}").as_str())
    );
    assert_eq!(pending.prompt, "Triage the overnight queue.");
    assert_eq!(pending.payload["kind"], "manual");
    assert!(
        pending.payload["requestedAtEpochMs"].as_i64().is_some(),
        "{:?}",
        pending.payload
    );

    let accepted = events(&runtime, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-trigger-accepted")
        .collect::<Vec<_>>();
    assert_eq!(accepted.len(), 1, "one accepted trigger");
    assert_eq!(accepted[0].payload["origin"], "manual");
    assert_eq!(accepted[0].payload["itemId"], pending.item_id.as_str());
    assert_eq!(accepted[0].payload["groupKey"], format!("manual:{chat_id}"));
    assert_eq!(accepted[0].payload["missedIntervals"], 0);
    assert_eq!(accepted[0].payload["catchUp"], false);
    assert_eq!(accepted[0].payload["sourceId"], Value::Null);

    let item_id = pending.item_id.clone();
    let runtime = Arc::new(Mutex::new(runtime));
    ResidentSupervisor::new(Arc::clone(&runtime))
        .tick()
        .expect("dispatch tick");
    wait_until(&runtime, |core| {
        item(core, &item_id).status == QueueStatus::Completed
    });

    let core = runtime.lock().expect("runtime lock");
    assert_eq!(
        item(&core, &item_id).result_text.as_deref(),
        Some("run now answer")
    );
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Idle);
    let started = events(&core, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-pass-started")
        .collect::<Vec<_>>();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].payload["origin"], "manual");
}

/// Two clicks while the first prompt is pending collapse into one extra run.
#[test]
fn a_second_run_now_coalesces_into_one_pending_manual_item() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    runtime
        .command(command(
            "cmd.run-now.1",
            "resident_run_now",
            Some(&chat_id),
            json!({}),
        ))
        .expect("first run now");
    let first = runtime
        .residents
        .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
        .expect("queue")
        .pending[0]
        .item_id
        .clone();

    runtime
        .command(command(
            "cmd.run-now.2",
            "resident_run_now",
            Some(&chat_id),
            json!({"prompt": "Second click"}),
        ))
        .expect("second run now");

    let queue = runtime
        .residents
        .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
        .expect("queue");
    assert_eq!(queue.pending_count, 1, "one extra run, not a stack");
    assert_eq!(queue.pending[0].prompt, "Second click");
    assert_eq!(
        runtime
            .residents
            .get_item(&first)
            .expect("first row")
            .expect("first row")
            .status,
        QueueStatus::Superseded
    );
    let accepted = events(&runtime, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-trigger-accepted")
        .collect::<Vec<_>>();
    assert_eq!(accepted.len(), 2, "both clicks are audited");
    assert_eq!(
        accepted[1].payload["coalescedItemIds"],
        json!([first]),
        "the audit names the prompt the second click folded in"
    );
}

/// Run now never lifts a pause the user did not ask for, and never revives a
/// completed Resident.
#[test]
fn run_now_refuses_a_reasoned_pause_a_completed_resident_and_a_bad_payload() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);

    runtime
        .residents
        .set_resident_state(
            &chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Paused,
            Some(PauseReason::Budget),
            Some("the daily budget is spent"),
            now_epoch_ms(),
        )
        .expect("pause with a reason");
    let error = runtime
        .command(command(
            "cmd.run-now.budget",
            "resident_run_now",
            Some(&chat_id),
            json!({}),
        ))
        .expect_err("a budget pause refuses Run now");
    assert!(
        error.contains("Run now never resumes this pause"),
        "{error}"
    );
    assert!(error.contains("budget"), "{error}");
    assert!(
        error.contains("the daily budget is spent"),
        "the durable detail is surfaced: {error}"
    );
    assert_eq!(
        runtime
            .residents
            .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending_count,
        0,
        "a refused Run now queues nothing"
    );

    // A malformed prompt is refused before anything is written.
    let error = runtime
        .command(command(
            "cmd.run-now.bad-prompt",
            "resident_run_now",
            Some(&chat_id),
            json!({"prompt": 5}),
        ))
        .expect_err("a non-string prompt is refused");
    assert!(error.contains("prompt must be a string"), "{error}");
    let error = runtime
        .command(command(
            "cmd.run-now.bad-shape",
            "resident_run_now",
            Some(&chat_id),
            json!(["prompt"]),
        ))
        .expect_err("a non-object payload is refused");
    assert!(error.contains("object payload"), "{error}");

    runtime
        .residents
        .set_resident_state(
            &chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Completed,
            None,
            None,
            now_epoch_ms(),
        )
        .expect("complete");
    let error = runtime
        .command(command(
            "cmd.run-now.complete",
            "resident_run_now",
            Some(&chat_id),
            json!({}),
        ))
        .expect_err("a completed Resident refuses Run now");
    assert!(error.contains("is complete"), "{error}");
}

/// A user pause is lifted by Run now, through the one resume transition.
#[test]
fn run_now_resumes_a_user_pause_and_queues_the_pass() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    runtime
        .command(command(
            "cmd.run-now.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause");
    let source_id = snapshot(&runtime, &chat_id).sources[0].source_id.clone();
    // A stale cursor: the pause happened long after the boundary.
    runtime
        .residents
        .arm_interval(&source_id, now_epoch_ms() - 3_600_000)
        .expect("a stale cursor");

    let receipt = runtime
        .command(command(
            "cmd.run-now.go",
            "resident_run_now",
            Some(&chat_id),
            json!({"prompt": "Go now"}),
        ))
        .expect("run now lifts the user pause");
    assert!(receipt.accepted);

    let record = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Idle);
    assert_eq!(record.pause_reason, None);

    let states = events(&runtime, &chat_id)
        .into_iter()
        .filter(|event| event.kind == "chat.resident-state-changed")
        .collect::<Vec<_>>();
    let resumed = states.last().expect("the resume fact");
    assert_eq!(resumed.payload["cause"], "run_now");
    assert_eq!(resumed.payload["state"], "idle");
    assert_eq!(resumed.payload["reason"], "user");

    let queue = runtime
        .residents
        .queue_snapshot(&chat_id, RESIDENT_BRANCH_ID)
        .expect("queue");
    assert_eq!(queue.pending_count, 1);
    assert_eq!(queue.pending[0].prompt, "Go now");
    assert_eq!(queue.pending[0].origin, QueueOrigin::Manual);

    // The resume re-armed the schedule instead of bursting through the hour it
    // was paused for.
    let source = runtime
        .residents
        .list_sources(&chat_id, RESIDENT_BRANCH_ID)
        .expect("sources")
        .into_iter()
        .find(|source| source.source_id == source_id)
        .expect("interval source");
    assert!(
        source.next_due_at_epoch_ms.expect("a cursor") > now_epoch_ms(),
        "the cursor moved into the future"
    );
}

/// Run now resolves its prompt: the caller's payload first, then the Resident's
/// standing prompt, then the deterministic default. A trigger source never
/// speaks for a manual click, so its template is not consulted here.
#[test]
fn run_now_prefers_the_payload_then_the_resident_prompt_then_the_default() {
    let (_root, mut runtime) = open();

    // No prompt anywhere: the deterministic default keeps it runnable.
    runtime
        .command(command(
            "cmd.resident.bare",
            "new_resident",
            None,
            json!({"title": "Bare runner", "workflowId": "workflow.simple-chat"}),
        ))
        .expect("create a Resident without sources");
    let bare = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    runtime
        .command(command(
            "cmd.bare.run",
            "resident_run_now",
            Some(&bare),
            json!({}),
        ))
        .expect("run now");
    assert_eq!(
        runtime
            .residents
            .queue_snapshot(&bare, RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending[0]
            .prompt,
        "Run now: Bare runner."
    );

    // A standing prompt plus a daily source with its own template.
    runtime
        .command(command(
            "cmd.resident.standing",
            "new_resident",
            None,
            json!({
                "title": "Standing runner",
                "workflowId": "workflow.simple-chat",
                "prompt": "Standing check of {source} at {time}.",
                "sources": [{
                    "kind": "interval",
                    "config": {"schedule": {"kind": "daily", "at": "06:00"}},
                    "prompt": "Source check of {source} at {time}."
                }]
            }),
        ))
        .expect("create a Resident with a standing prompt and a source template");
    let standing = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    let view = snapshot(&runtime, &standing);
    assert_eq!(
        view.resident.prompt.as_deref(),
        Some("Standing check of {source} at {time}."),
        "the creation payload stores the standing prompt"
    );
    assert_eq!(
        view.sources[0].prompt.as_deref(),
        Some("Source check of {source} at {time}."),
        "the source keeps its own template"
    );

    runtime
        .command(command(
            "cmd.standing.run",
            "resident_run_now",
            Some(&standing),
            json!({}),
        ))
        .expect("run now");
    let prompt = runtime
        .residents
        .queue_snapshot(&standing, RESIDENT_BRANCH_ID)
        .expect("queue")
        .pending[0]
        .prompt
        .clone();
    assert!(
        prompt.starts_with("Standing check of Standing runner at "),
        "the standing prompt is rendered for now, not the source template: {prompt}"
    );
    assert!(!prompt.contains("{time}"), "{prompt}");
    assert!(!prompt.contains("{source}"), "{prompt}");

    // The caller's payload wins over the standing prompt, verbatim.
    runtime
        .command(command(
            "cmd.standing.run.payload",
            "resident_run_now",
            Some(&standing),
            json!({"prompt": "Investigate the failed import."}),
        ))
        .expect("run now with a payload");
    assert_eq!(
        runtime
            .residents
            .queue_snapshot(&standing, RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending[0]
            .prompt,
        "Investigate the failed import."
    );
}

/// A legacy interval payload is stored as the v2 schedule through the command
/// surface, and keeps working.
#[test]
fn a_source_created_with_legacy_seconds_is_stored_as_a_schedule() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    let sources = snapshot(&runtime, &chat_id).sources;
    assert_eq!(
        sources[0].config,
        json!({
            "schedule": { "kind": "every", "value": 1, "unit": "minutes" },
            "jitterSeconds": 0
        }),
        "the write states one shape"
    );
    assert!(sources[0].next_due_at_epoch_ms.is_some());
}

/// Editing a prompt keeps an interval cursor; changing the schedule re-arms it.
#[test]
fn editing_a_schedule_re_arms_it_while_editing_the_prompt_keeps_the_cursor() {
    let (_root, mut runtime) = open();
    let chat_id = created(&mut runtime);
    let source_id = snapshot(&runtime, &chat_id).sources[0].source_id.clone();
    let due = now_epoch_ms() + 3_600_000;
    runtime
        .residents
        .arm_interval(&source_id, due)
        .expect("a cursor the operator did not set");

    runtime
        .command(command(
            "cmd.schedule.prompt-only",
            "resident_source_upsert",
            Some(&chat_id),
            json!({
                "sourceId": source_id,
                "kind": "interval",
                "config": {"schedule": {"kind": "every", "value": 1, "unit": "minutes"}},
                "prompt": "A different prompt."
            }),
        ))
        .expect("edit only the prompt");
    let source = snapshot(&runtime, &chat_id)
        .sources
        .into_iter()
        .find(|source| source.source_id == source_id)
        .expect("interval source");
    assert_eq!(
        source.next_due_at_epoch_ms,
        Some(due),
        "an unchanged schedule keeps its phase"
    );

    runtime
        .command(command(
            "cmd.schedule.daily",
            "resident_source_upsert",
            Some(&chat_id),
            json!({
                "sourceId": source_id,
                "kind": "interval",
                "config": {"schedule": {"kind": "daily", "at": "06:00"}}
            }),
        ))
        .expect("change the schedule");
    let source = snapshot(&runtime, &chat_id)
        .sources
        .into_iter()
        .find(|source| source.source_id == source_id)
        .expect("interval source");
    assert_eq!(source.config["schedule"]["kind"], "daily");
    let cursor = source.next_due_at_epoch_ms.expect("a re-armed cursor");
    assert_ne!(cursor, due, "the stale fixed-rate cursor is not inherited");
    assert!(
        cursor > now_epoch_ms(),
        "a changed schedule is a new phase, armed from now"
    );
}

// ---------------------------------------------------------------------------
// Restart: a fresh Run and a superseded old Run
// ---------------------------------------------------------------------------

fn restart_command(command_id: &str, chat_id: &str) -> UiCommandInput {
    command(command_id, "resident_restart", Some(chat_id), json!({}))
}

#[test]
fn restart_creates_and_selects_a_new_run_and_supersedes_the_old_one() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let old_chat = created(&mut runtime);
    seed_conversation(&mut runtime, &old_chat, "cmd.restart.seed");
    let old_source_id = snapshot(&runtime, &old_chat).sources[0].source_id.clone();
    runtime
        .command(command(
            "cmd.restart.prompt",
            "resident_settings_update",
            Some(&old_chat),
            json!({"prompt": "Carry the standing prompt over."}),
        ))
        .expect("set the standing prompt");
    admit(
        &runtime,
        &old_chat,
        "queue.pending.restart",
        QueueOrigin::Interval,
    );
    let old_events_before = event_count(&runtime, &old_chat);

    let receipt = runtime
        .command(restart_command("cmd.restart.one", &old_chat))
        .expect("restart the Resident");
    assert!(receipt.accepted);
    let new_chat = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    assert_ne!(new_chat, old_chat, "Restart selects the new Run");
    assert_eq!(
        runtime.snapshot(u64::MAX).expect("snapshot").history.len(),
        2,
        "the old Run stays listed next to its successor"
    );

    let next = snapshot(&runtime, &new_chat);
    assert_eq!(next.resident.title, "Nightly triage");
    assert_eq!(next.resident.state, "idle");
    assert_eq!(
        next.resident.prompt.as_deref(),
        Some("Carry the standing prompt over.")
    );
    assert_eq!(next.resident.daily_budget_usd_per_day, Some(2.5));
    assert_eq!(next.resident.provider_retry_limit, 4);
    assert_eq!(next.sources.len(), 1);
    assert_ne!(
        next.sources[0].source_id, old_source_id,
        "every copied source gets a fresh identity"
    );
    assert_eq!(
        next.sources[0].next_due_at_epoch_ms, None,
        "a restart arms its sources on the next tick instead of firing"
    );
    assert_eq!(next.resident.last_pass_started_at_epoch_ms, None);
    assert_eq!(next.queue.pending_count, 0);

    let old = snapshot(&runtime, &old_chat);
    assert_eq!(old.resident.state, "superseded");
    assert!(old.sources.iter().all(|source| !source.enabled));
    assert_eq!(old.queue.pending_count, 0);
    assert_eq!(
        old.queue.pending.len(),
        0,
        "pending work is dropped with the old Run"
    );

    let old_events = events(&runtime, &old_chat);
    assert!(old_events.len() > old_events_before);
    let transition = old_events
        .iter()
        .find(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload["state"] == "superseded"
                && event.payload["cause"] == "restart"
        })
        .expect("the terminal transition is audited");
    assert_eq!(transition.payload["passCancelled"], false);
    let link = old_events
        .iter()
        .find(|event| event.kind == "chat.resident-restarted")
        .expect("the link to the new Run is recorded");
    assert_eq!(link.payload["residentId"], old_chat);
    assert_eq!(link.payload["newChatId"], new_chat);
    assert!(
        old_events.iter().any(|event| event.kind == "message.user"),
        "the old conversation is kept"
    );

    let new_events = events(&runtime, &new_chat);
    assert_eq!(
        new_events
            .iter()
            .filter(|event| event.kind == "chat.resident-created")
            .count(),
        1
    );
    assert_eq!(
        new_events
            .iter()
            .filter(|event| event.kind == "chat.resident-source-changed")
            .count(),
        1
    );
    assert!(
        !new_events.iter().any(|event| event.kind == "message.user"),
        "the new Run starts with an empty conversation"
    );

    // A retry of the same command is the same restart, not a second Run.
    runtime
        .command(restart_command("cmd.restart.one", &old_chat))
        .expect("replayed restart");
    assert_eq!(
        runtime.snapshot(u64::MAX).expect("snapshot").history.len(),
        2
    );
    assert_eq!(
        runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id,
        new_chat
    );

    // Every mutating action on the superseded Run refuses and names its
    // successor. Manual input goes through the dispatch gate, not this surface.
    let refusals = [
        ("resident_pause", json!({})),
        ("resident_resume", json!({})),
        ("resident_stop_pass", json!({})),
        ("resident_run_now", json!({})),
        (
            "resident_source_upsert",
            json!({"kind": "api", "config": {}}),
        ),
        ("resident_source_delete", json!({"sourceId": old_source_id})),
        (
            "resident_settings_update",
            json!({"prompt": "never applied"}),
        ),
    ];
    for (index, (action, payload)) in refusals.into_iter().enumerate() {
        let error = runtime
            .command(command(
                &format!("cmd.restart.refuse.{index}"),
                action,
                Some(&old_chat),
                payload,
            ))
            .expect_err("a superseded Run refuses the action");
        assert!(error.contains("already restarted"), "{action}: {error}");
        assert!(
            error.contains(&new_chat),
            "{action} names the new Run: {error}"
        );
    }
    // Manual input is a `start`, which the ordinary command path only accepts
    // for the selected Chat; select the old Run first, as the UI would.
    runtime
        .command(command(
            "cmd.restart.select-old",
            "select_chat",
            Some(&old_chat),
            json!({}),
        ))
        .expect("select the superseded Run");
    let manual = send_at_head(
        &mut runtime,
        command(
            "cmd.restart.manual",
            "start",
            Some(&old_chat),
            json!({"input": "one more", "attachments": []}),
        ),
    )
    .expect_err("manual input is refused on a superseded Run");
    assert!(manual.contains("already restarted"), "{manual}");
    let again = runtime
        .command(restart_command("cmd.restart.two", &old_chat))
        .expect_err("a second restart of the same Run is refused");
    assert!(again.contains("already restarted"), "{again}");
}

#[test]
fn restart_works_from_completed_and_paused_runs() {
    let (_root, mut runtime) = open();
    let paused = created(&mut runtime);
    runtime
        .command(command(
            "cmd.restart.pause",
            "resident_pause",
            Some(&paused),
            json!({}),
        ))
        .expect("pause");
    runtime
        .command(restart_command("cmd.restart.from-paused", &paused))
        .expect("restart a paused Resident");
    assert_eq!(snapshot(&runtime, &paused).resident.state, "superseded");

    let completed = {
        runtime
            .command(new_resident("cmd.resident.create.completed"))
            .expect("second Resident");
        runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id
    };
    runtime
        .residents
        .set_resident_state(
            &completed,
            RESIDENT_BRANCH_ID,
            ResidentState::Completed,
            None,
            None,
            now_epoch_ms(),
        )
        .expect("complete the Resident");
    let receipt = runtime
        .command(restart_command("cmd.restart.from-completed", &completed))
        .expect("restart a completed Resident");
    assert!(receipt.accepted);
    assert_eq!(snapshot(&runtime, &completed).resident.state, "superseded");
    let selected = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    assert_ne!(selected, completed);
    assert_eq!(snapshot(&runtime, &selected).resident.state, "idle");
}

// ---------------------------------------------------------------------------
// Restart: the current configuration is validated before anything is lost
// ---------------------------------------------------------------------------

/// A Resident on its own saved, executable workflow with one enabled source and
/// one pending queue item: the state a refused Restart has to keep intact.
fn seated_resident(runtime: &mut DesktopRuntime, slug: &str, title: &str) -> (String, String) {
    let saved = runtime
        .workflow_save_as(WorkflowSaveAsInput {
            command_id: format!("cmd.workflow.{slug}"),
            name: title.into(),
            document: resident_wait_workflow(title, false),
        })
        .expect("save the Resident's workflow");
    runtime
        .command(command(
            &format!("cmd.resident.{slug}"),
            "new_resident",
            None,
            json!({
                "title": title,
                "workflowId": saved.workflow_id,
                "sources": [{
                    "kind": "interval",
                    "config": {"intervalSeconds": 60, "jitterSeconds": 0}
                }]
            }),
        ))
        .expect("create the Resident");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    admit(
        runtime,
        &chat_id,
        &format!("queue.{slug}"),
        QueueOrigin::Interval,
    );
    (chat_id, saved.workflow_id)
}

/// Replaces a saved workflow in place, exactly as the editor would.
fn rewrite_workflow(runtime: &mut DesktopRuntime, workflow_id: &str, document: Value) {
    let version = runtime.documents.workflow_snapshot_for(workflow_id).version;
    let mut document = document;
    document["id"] = Value::String(workflow_id.to_owned());
    runtime
        .documents
        .save_workflow_document(workflow_id, version, document)
        .expect("save the edited workflow");
}

/// Asserts a refused Restart left the old Run, its sources, its queue and the
/// sidebar exactly as they were.
fn assert_restart_changed_nothing(runtime: &DesktopRuntime, chat_id: &str, event_count: usize) {
    let row = runtime
        .residents
        .load_resident(chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        row.state,
        ResidentState::Idle,
        "the old Run keeps its state"
    );
    let current = snapshot(runtime, chat_id);
    assert_eq!(current.resident.state, "idle");
    assert_eq!(current.sources.len(), 1, "the old Run keeps its source");
    assert!(current.sources[0].enabled);
    assert_eq!(
        current.queue.pending_count, 1,
        "the old Run keeps its queue"
    );
    assert_eq!(
        runtime.snapshot(u64::MAX).expect("snapshot").history.len(),
        1,
        "no successor Run is created or selected"
    );
    assert_eq!(
        events(runtime, chat_id).len(),
        event_count,
        "a refusal writes no facts"
    );
}

#[test]
fn restart_refuses_a_deleted_workflow_and_keeps_the_run() {
    let (_root, mut runtime) = open();
    let (chat_id, workflow_id) =
        seated_resident(&mut runtime, "restart-deleted", "Deleted workflow");
    let before = events(&runtime, &chat_id).len();
    runtime
        .workflow_delete(WorkflowTargetInput {
            command_id: "cmd.workflow.delete".into(),
            workflow_id: workflow_id.clone(),
        })
        .expect("delete the workflow");

    let error = runtime
        .command(restart_command("cmd.restart.deleted-workflow", &chat_id))
        .expect_err("a missing workflow refuses the Restart");
    assert!(
        error.contains(&format!(
            "workflow '{workflow_id}' no longer exists in the workflow library"
        )),
        "{error}"
    );
    assert!(error.contains("before restarting"), "{error}");
    assert_restart_changed_nothing(&runtime, &chat_id, before);
}

#[test]
fn restart_refuses_a_workflow_that_is_no_longer_executable() {
    let (_root, mut runtime) = open();
    let (chat_id, workflow_id) = seated_resident(&mut runtime, "restart-broken", "Broken workflow");
    let before = events(&runtime, &chat_id).len();

    // The editor keeps a node type this build has no executor for; execution
    // refuses it, which is exactly the edit that must not cost the old Run.
    let mut edited = resident_wait_workflow("Broken workflow", false);
    edited["nodes"]
        .as_array_mut()
        .expect("nodes")
        .push(json!({"id": "plugin.1", "label": "Plugin", "type": "plugin.custom"}));
    rewrite_workflow(&mut runtime, &workflow_id, edited);

    let error = runtime
        .command(restart_command("cmd.restart.broken-workflow", &chat_id))
        .expect_err("a non-executable workflow refuses the Restart");
    assert!(
        error.contains(&format!("workflow '{workflow_id}' is not executable")),
        "{error}"
    );
    assert!(error.contains("plugin.1"), "the node is named: {error}");
    assert!(error.contains("before restarting"), "{error}");
    assert_restart_changed_nothing(&runtime, &chat_id, before);
}

#[test]
fn restart_refuses_a_workflow_that_gained_an_approval_node() {
    let (_root, mut runtime) = open();
    let (chat_id, workflow_id) =
        seated_resident(&mut runtime, "restart-approval", "Approval workflow");
    let before = events(&runtime, &chat_id).len();
    rewrite_workflow(
        &mut runtime,
        &workflow_id,
        resident_wait_workflow("Approval workflow", true),
    );

    let error = runtime
        .command(restart_command("cmd.restart.approval", &chat_id))
        .expect_err("an approval node refuses the Restart");
    assert!(error.contains("approval node"), "{error}");
    assert!(error.contains("Review the plan"), "{error}");
    assert!(error.contains("approval.1"), "{error}");
    assert!(error.contains("before restarting"), "{error}");
    assert_restart_changed_nothing(&runtime, &chat_id, before);
}

/// Saves one selectable project into Settings, as the project page would.
fn add_project(runtime: &mut DesktopRuntime, project_id: &str, name: &str) {
    let current = runtime.settings_v2_snapshot();
    let mut settings = current.settings.clone();
    settings.projects.push(ProjectConfigurationV2 {
        id: project_id.into(),
        name: name.into(),
        workspace: WorkspaceConfigurationV2 {
            kind: WorkspaceKindV2::LocalDirectory,
            location: "/workspace/resident-restart".into(),
        },
        default_workflow_id: None,
        portable_history_enabled: false,
    });
    runtime
        .settings_v2_commit(SettingsV2CommitInput {
            command_id: format!("settings.project.{project_id}"),
            expected_version: current.version,
            settings,
        })
        .expect("save the project");
}

#[test]
fn restart_refuses_a_deleted_project_and_keeps_the_run() {
    let (_root, mut runtime) = open();
    add_project(&mut runtime, "project.restart", "Restart project");
    let saved = runtime
        .workflow_save_as(WorkflowSaveAsInput {
            command_id: "cmd.workflow.restart-project".into(),
            name: "Project workflow".into(),
            document: resident_wait_workflow("Project workflow", false),
        })
        .expect("save the workflow");
    runtime
        .command(command(
            "cmd.resident.restart-project",
            "new_resident",
            None,
            json!({
                "title": "Project Resident",
                "workflowId": saved.workflow_id,
                "projectId": "project.restart",
                "sources": [{
                    "kind": "interval",
                    "config": {"intervalSeconds": 60, "jitterSeconds": 0}
                }]
            }),
        ))
        .expect("create a Resident in the project");
    let chat_id = runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id;
    admit(
        &runtime,
        &chat_id,
        "queue.restart-project",
        QueueOrigin::Interval,
    );
    let before = events(&runtime, &chat_id).len();

    // The project is removed while the Resident still names it.
    let current = runtime.settings_v2_snapshot();
    let mut settings = current.settings.clone();
    settings
        .projects
        .retain(|project| project.id != "project.restart");
    runtime
        .settings_v2_commit(SettingsV2CommitInput {
            command_id: "settings.project.restart-delete".into(),
            expected_version: current.version,
            settings,
        })
        .expect("delete the project");

    let error = runtime
        .command(restart_command("cmd.restart.deleted-project", &chat_id))
        .expect_err("a deleted project refuses the Restart");
    assert!(
        error.contains("project 'project.restart' is not saved"),
        "{error}"
    );
    assert!(error.contains("before restarting"), "{error}");
    assert_restart_changed_nothing(&runtime, &chat_id, before);
    let row = runtime
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        row.project_id.as_deref(),
        Some("project.restart"),
        "the old row still names its project"
    );
}

#[test]
fn a_refused_restart_never_cancels_the_live_pass() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let (old_chat, workflow_id) = seated_resident(&mut runtime, "restart-live", "Live pass");

    // The manual pass stays in flight until the test releases it.
    let (started, started_rx) = mpsc::channel();
    let started = Mutex::new(started);
    let release = Arc::new(AtomicBool::new(false));
    let release_pass = Arc::clone(&release);
    runtime.install_test_pipeline(move |request| {
        started.lock().expect("started sender").send(()).ok();
        while !release_pass.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(fixture_result(
            &request,
            "the pass survived the refused restart",
        ))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let head = {
        let core = runtime.lock().expect("runtime lock");
        core.history
            .for_chat(&old_chat)
            .expect("bound history")
            .head()
            .expect("head")
    };
    let mut manual = command(
        "cmd.restart.live.start",
        "start",
        Some(&old_chat),
        json!({"input": "Triage now.", "attachments": []}),
    );
    manual.expected_version = head;
    let worker = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || dispatch_chat_command(runtime, manual))
    };
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the manual pass reached the pipeline");

    // The workflow breaks while the pass is live: the Refusal must not signal
    // the Stop controller, so the pass still finishes on its own.
    let mut edited = resident_wait_workflow("Live pass", false);
    edited["nodes"]
        .as_array_mut()
        .expect("nodes")
        .push(json!({"id": "plugin.1", "label": "Plugin", "type": "plugin.custom"}));
    rewrite_workflow(
        &mut runtime.lock().expect("runtime lock"),
        &workflow_id,
        edited,
    );
    let error = runtime
        .lock()
        .expect("runtime lock")
        .command(restart_command("cmd.restart.live", &old_chat))
        .expect_err("the broken workflow refuses the Restart");
    assert!(error.contains("is not executable"), "{error}");

    release.store(true, Ordering::SeqCst);
    let settled = worker.join().expect("the manual pass thread");
    assert!(settled.is_ok(), "the untouched pass settles: {settled:?}");

    let core = runtime.lock().expect("runtime lock");
    let events = core
        .history
        .events_for_chat(&StableId::parse(old_chat.clone()).expect("Chat ID"))
        .expect("events");
    assert!(
        !events.iter().any(|event| event.kind == "chat.turn_stopped"),
        "a refused Restart never stops the pass"
    );
    let record = core
        .residents
        .load_resident(&old_chat, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.state,
        ResidentState::Idle,
        "the old Run was never superseded"
    );
    assert_eq!(
        core.snapshot(u64::MAX).expect("snapshot").history.len(),
        1,
        "no successor Run was created"
    );
}

#[test]
fn restart_cancels_a_running_manual_pass_first() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let old_chat = created(&mut runtime);

    // The manual pass registers for cancellation exactly as the pipeline does
    // and waits for Stop, so the restart's signal is deterministic.
    let (started, started_rx) = mpsc::channel();
    let started = Mutex::new(started);
    let controller = runtime.cancellation_controller();
    runtime.install_test_pipeline(move |request| {
        let token = CancellationToken::default();
        let _active = controller.register(
            request.chat_id.as_str(),
            request.run_id.as_str(),
            token.clone(),
        )?;
        started.lock().expect("started sender").send(()).ok();
        while !token.is_cancelled() {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(fixture_result(&request, "stopped by a restart"))
    });

    let runtime = Arc::new(Mutex::new(runtime));
    let head = {
        let core = runtime.lock().expect("runtime lock");
        core.history
            .for_chat(&old_chat)
            .expect("bound history")
            .head()
            .expect("head")
    };
    let mut manual = command(
        "cmd.restart.manual.start",
        "start",
        Some(&old_chat),
        json!({"input": "Triage now.", "attachments": []}),
    );
    manual.expected_version = head;
    let worker = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || dispatch_chat_command(runtime, manual))
    };
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the manual pass reached the pipeline");

    let receipt = runtime
        .lock()
        .expect("runtime lock")
        .command(restart_command("cmd.restart.running", &old_chat))
        .expect("restart over a live pass");
    assert!(receipt.accepted);
    let identity = StableId::parse(old_chat.clone()).expect("Chat ID");
    wait_until(&runtime, |core| {
        core.history
            .events_for_chat(&identity)
            .is_ok_and(|events| events.iter().any(|event| event.kind == "chat.turn_stopped"))
    });
    let settled = worker.join().expect("the manual pass thread");
    assert!(settled.is_ok(), "the stopped pass settles: {settled:?}");

    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&old_chat, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.state,
        ResidentState::Superseded,
        "the old pass settles without resurrecting the Run"
    );
    let events = core.history.events_for_chat(&identity).expect("events");
    let transition = events
        .iter()
        .find(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload["cause"] == "restart"
                && event.payload["state"] == "superseded"
        })
        .expect("the restart transition is audited");
    assert_eq!(
        transition.payload["passCancelled"], true,
        "the audit says the live pass was cancelled"
    );
    let new_chat = core
        .history
        .current_chat_identity()
        .expect("identity")
        .expect("selected")
        .chat_id
        .to_string();
    assert_ne!(new_chat, old_chat);
}

#[test]
fn a_superseded_run_is_never_dispatched() {
    let (_root, mut runtime) = open();
    let old_chat = created(&mut runtime);
    runtime
        .command(restart_command("cmd.restart.supersede", &old_chat))
        .expect("restart");
    // Even a prompt injected directly behind the command surface cannot make
    // the old Run runnable again.
    admit(
        &runtime,
        &old_chat,
        "queue.after.restart",
        QueueOrigin::Interval,
    );
    runtime
        .residents
        .set_resident_state(
            &old_chat,
            RESIDENT_BRANCH_ID,
            ResidentState::Running,
            None,
            None,
            now_epoch_ms(),
        )
        .expect("the store keeps the superseded state");

    let runtime = Arc::new(Mutex::new(runtime));
    let supervisor = ResidentSupervisor::new(Arc::clone(&runtime));
    supervisor.tick().expect("one dispatch tick");

    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&old_chat, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(
        record.state,
        ResidentState::Superseded,
        "nothing can move a superseded Run out of its terminal state"
    );
    let item = core
        .residents
        .get_item("queue.after.restart")
        .expect("queue item")
        .expect("queue item");
    assert_eq!(
        item.status,
        QueueStatus::Pending,
        "a superseded Run is never claimed"
    );
}

//! Focused store tests for admission coalescing, queue ordering, recovery,
//! clearing, idempotency, and the v3-to-v4 migration.

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;
use serde_json::json;

use super::{
    AdmitError, CreateResidentRequest, NewQueueItem, PauseReason, QueueOrigin, QueueStatus,
    ResidentSourceKind, ResidentState, ResidentStore,
};
use crate::LocalHistoryStore;

const CHAT: &str = "chat_resident";
const BRANCH: &str = "main";
const BASE: i64 = 1_700_000_000_000;

fn temp_path(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir()
        .join(format!("aworkit-residents-{label}-{nonce}"))
        .join("history.sqlite3")
}

fn store(label: &str) -> (ResidentStore, PathBuf) {
    let path = temp_path(label);
    let store = ResidentStore::open(&path).expect("open resident store");
    (store, path)
}

fn create(store: &ResidentStore) {
    store
        .create_resident(&CreateResidentRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            title: "Nightly triage".into(),
            workflow_id: "workflow_default".into(),
            project_id: None,
            daily_budget_micros: None,
            provider_retry_limit: 10,
            prompt: None,
            created_at_epoch_ms: BASE,
        })
        .expect("create resident");
}

fn item(
    id: &str,
    prompt_id: &str,
    origin: QueueOrigin,
    group_key: Option<&str>,
    created_at_epoch_ms: i64,
) -> NewQueueItem {
    NewQueueItem {
        item_id: id.into(),
        chat_id: CHAT.into(),
        branch_id: BRANCH.into(),
        source_id: None,
        origin,
        group_key: group_key.map(str::to_owned),
        prompt: format!("prompt for {id}"),
        payload: json!({}),
        prompt_id: Some(prompt_id.into()),
        idempotency_key: None,
        callback_url: None,
        created_at_epoch_ms,
    }
}

#[test]
fn coalesces_a_group_key_and_keeps_the_superseded_row() {
    let (store, path) = store("coalesce");
    create(&store);
    let first = item(
        "item-1",
        "prompt-1",
        QueueOrigin::Interval,
        Some("tick:src-1"),
        BASE,
    );
    let second = item(
        "item-2",
        "prompt-2",
        QueueOrigin::Interval,
        Some("tick:src-1"),
        BASE + 1,
    );

    let admitted = store.admit(&first).expect("first admission");
    assert!(admitted.superseded_item_ids.is_empty());
    assert_eq!(admitted.item.status, QueueStatus::Pending);

    let admitted = store.admit(&second).expect("second admission");
    assert_eq!(admitted.superseded_item_ids, vec!["item-1".to_owned()]);
    assert_eq!(admitted.item.status, QueueStatus::Pending);

    let superseded = store
        .get_prompt(CHAT, "prompt-1")
        .expect("read prompt")
        .expect("prompt exists");
    assert_eq!(superseded.status, QueueStatus::Superseded);
    assert_eq!(superseded.superseded_by.as_deref(), Some("item-2"));
    assert_eq!(superseded.created_at_epoch_ms, BASE);
    assert_eq!(superseded.finished_at_epoch_ms, None);

    let snapshot = store.queue_snapshot(CHAT, BRANCH).expect("snapshot");
    assert_eq!(snapshot.pending_count, 1);
    assert_eq!(snapshot.pending[0].item_id, "item-2");

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn watch_merge_unions_paths_and_events_from_superseded_items() {
    let (store, path) = store("watch-merge");
    create(&store);
    let mut first = item(
        "item-1",
        "prompt-1",
        QueueOrigin::Watch,
        Some("watch:src-1"),
        BASE,
    );
    first.payload = json!({
        "kind": "watch",
        "root": "/tmp/project",
        "paths": ["a", "b"],
        "events": [{"kind": "create", "path": "a"}]
    });
    let mut second = item(
        "item-2",
        "prompt-2",
        QueueOrigin::Watch,
        Some("watch:src-1"),
        BASE + 1,
    );
    second.payload = json!({
        "kind": "watch",
        "root": "/tmp/project",
        "paths": ["c", "a"],
        "events": [
            {"kind": "modify", "path": "c"},
            {"kind": "create", "path": "a"}
        ]
    });

    store.admit(&first).expect("first watch admission");
    let admitted = store.admit(&second).expect("second watch admission");
    assert_eq!(admitted.superseded_item_ids, vec!["item-1".to_owned()]);

    let paths = admitted
        .item
        .payload
        .get("paths")
        .and_then(serde_json::Value::as_array)
        .expect("merged paths");
    assert_eq!(paths.len(), 3, "new paths plus the earlier distinct path");
    for expected in ["a", "b", "c"] {
        assert!(
            paths.iter().any(|path| path == expected),
            "path {expected} survived the merge"
        );
    }
    let events = admitted
        .item
        .payload
        .get("events")
        .and_then(serde_json::Value::as_array)
        .expect("merged events");
    assert_eq!(events.len(), 2, "duplicate event entries are not repeated");

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn dispatches_fifo_and_never_claims_two_passes_at_once() {
    let (store, path) = store("fifo");
    create(&store);
    let first = item("item-1", "prompt-1", QueueOrigin::Api, None, BASE);
    let second = item("item-2", "prompt-2", QueueOrigin::Api, None, BASE + 10);
    store.admit(&first).expect("first admission");
    store.admit(&second).expect("second admission");

    let next = store
        .next_pending(CHAT, BRANCH)
        .expect("next pending")
        .expect("item pending");
    assert_eq!(next.item_id, "item-1");

    let claimed = store
        .claim_next(CHAT, BRANCH, BASE + 20)
        .expect("claim")
        .expect("first item claimed");
    assert_eq!(claimed.item_id, "item-1");
    assert_eq!(claimed.status, QueueStatus::Running);
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .state,
        ResidentState::Running
    );

    assert!(
        store
            .claim_next(CHAT, BRANCH, BASE + 21)
            .expect("second claim")
            .is_none(),
        "a running item blocks a second claim"
    );

    store
        .finish_item(
            "item-1",
            QueueStatus::Completed,
            Some("answer"),
            Some((10, 12)),
            None,
            BASE + 30,
        )
        .expect("finish first");
    let resident = store
        .record_pass_finished(CHAT, BRANCH, BASE + 30, Some("completed"))
        .expect("record finish");
    assert_eq!(resident.state, ResidentState::Idle);

    let claimed = store
        .claim_next(CHAT, BRANCH, BASE + 31)
        .expect("claim second")
        .expect("second claimed");
    assert_eq!(claimed.item_id, "item-2");

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn refuses_the_101st_pending_prompt_without_a_partial_insert() {
    let (store, path) = store("cap");
    create(&store);
    for index in 0..100 {
        let admitted = item(
            &format!("item-{index}"),
            &format!("prompt-{index}"),
            QueueOrigin::Api,
            None,
            BASE + index,
        );
        store.admit(&admitted).expect("admission below the cap");
    }
    let overflow = item(
        "item-overflow",
        "prompt-overflow",
        QueueOrigin::Api,
        None,
        BASE + 1000,
    );
    let error = store.admit(&overflow).expect_err("queue is full");
    assert!(matches!(error, AdmitError::QueueFull { limit: 100 }));

    let snapshot = store.queue_snapshot(CHAT, BRANCH).expect("snapshot");
    assert_eq!(snapshot.pending_count, 100);
    assert!(
        store
            .get_prompt(CHAT, "prompt-overflow")
            .expect("lookup")
            .is_none(),
        "the refused item was not partially written"
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn clears_only_pending_items_and_can_filter_by_origin() {
    let (store, path) = store("clear");
    create(&store);
    store
        .admit(&item(
            "item-interval",
            "prompt-interval",
            QueueOrigin::Interval,
            Some("tick:src-1"),
            BASE,
        ))
        .expect("interval admission");
    store
        .admit(&item(
            "item-api-1",
            "prompt-api-1",
            QueueOrigin::Api,
            None,
            BASE + 1,
        ))
        .expect("first api admission");
    store
        .admit(&item(
            "item-api-2",
            "prompt-api-2",
            QueueOrigin::Api,
            None,
            BASE + 2,
        ))
        .expect("second api admission");

    let running = store
        .claim_next(CHAT, BRANCH, BASE + 3)
        .expect("claim")
        .expect("running item");
    assert_eq!(running.item_id, "item-interval");

    let dropped = store
        .clear_pending(CHAT, BRANCH, Some(QueueOrigin::Api), BASE + 4)
        .expect("clear api");
    assert_eq!(dropped, 2);

    let snapshot = store.queue_snapshot(CHAT, BRANCH).expect("snapshot");
    assert_eq!(snapshot.pending_count, 0);
    assert_eq!(
        snapshot.running.as_ref().map(|item| item.status),
        Some(QueueStatus::Running),
        "clearing pending work never touches the running pass"
    );
    assert_eq!(
        snapshot.running.as_ref().map(|item| item.item_id.as_str()),
        Some("item-interval")
    );
    assert_eq!(
        store
            .clear_pending(CHAT, BRANCH, None, BASE + 5)
            .expect("clear remaining"),
        0
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn claim_records_the_pass_start_timestamp_on_the_resident() {
    let (store, path) = store("claim-start");
    create(&store);
    store
        .admit(&item("item-1", "prompt-1", QueueOrigin::Api, None, BASE))
        .expect("admission");
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .last_pass_started_at_epoch_ms,
        None
    );

    let claimed = store
        .claim_next(CHAT, BRANCH, BASE + 7)
        .expect("claim")
        .expect("running item");
    assert_eq!(claimed.started_at_epoch_ms, Some(BASE + 7));

    let resident = store
        .load_resident(CHAT, BRANCH)
        .expect("load")
        .expect("resident");
    assert_eq!(resident.state, ResidentState::Running);
    assert_eq!(
        resident.last_pass_started_at_epoch_ms,
        Some(BASE + 7),
        "the claim records when the pass started, not only that it is running"
    );
    assert_eq!(resident.updated_at_epoch_ms, BASE + 7);

    // A second pass records its own start once the first has settled.
    store
        .finish_item(
            &claimed.item_id,
            QueueStatus::Completed,
            None,
            None,
            None,
            BASE + 8,
        )
        .expect("finish first pass");
    store
        .record_pass_finished(CHAT, BRANCH, BASE + 8, Some("completed"))
        .expect("record first pass");
    store
        .admit(&item(
            "item-2",
            "prompt-2",
            QueueOrigin::Api,
            None,
            BASE + 9,
        ))
        .expect("second admission");
    store
        .claim_next(CHAT, BRANCH, BASE + 10)
        .expect("claim")
        .expect("running item");
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .last_pass_started_at_epoch_ms,
        Some(BASE + 10)
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn refuses_a_stream_mode_outside_the_chat_and_resident_vocabulary() {
    let (store, path) = store("stream-mode");
    create(&store);
    assert_eq!(
        store.stream_mode(CHAT, BRANCH).expect("mode").as_deref(),
        Some("resident")
    );

    let error = store
        .set_stream_mode(CHAT, BRANCH, "scheduled")
        .expect_err("an unknown mode must be refused");
    assert!(error.to_string().contains("chat_streams.mode"), "{error}");
    assert_eq!(
        store.stream_mode(CHAT, BRANCH).expect("mode").as_deref(),
        Some("resident"),
        "a refused write leaves the stored mode unchanged"
    );

    store
        .set_stream_mode(CHAT, BRANCH, "chat")
        .expect("the chat vocabulary stays valid");
    assert_eq!(
        store.stream_mode(CHAT, BRANCH).expect("mode").as_deref(),
        Some("chat")
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn recovers_interrupted_residue_without_replaying_it() {
    let (store, path) = store("recovery");
    create(&store);
    store
        .admit(&item("item-1", "prompt-1", QueueOrigin::Api, None, BASE))
        .expect("admission");
    store
        .claim_next(CHAT, BRANCH, BASE + 1)
        .expect("claim")
        .expect("running");

    let recovered = store
        .recover_interrupted(CHAT, BRANCH, BASE + 2)
        .expect("recover");
    assert_eq!(recovered.failed_item_ids, vec!["item-1".to_owned()]);
    assert!(recovered.resident_paused);

    let failed = store
        .get_prompt(CHAT, "prompt-1")
        .expect("read prompt")
        .expect("prompt exists");
    assert_eq!(failed.status, QueueStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("interrupted"));
    assert_eq!(failed.finished_at_epoch_ms, Some(BASE + 2));

    let resident = store
        .load_resident(CHAT, BRANCH)
        .expect("load")
        .expect("resident");
    assert_eq!(resident.state, ResidentState::Paused);
    assert_eq!(resident.pause_reason, Some(PauseReason::Interrupted));

    let recovered_again = store
        .recover_interrupted(CHAT, BRANCH, BASE + 3)
        .expect("idempotent recovery");
    assert!(recovered_again.failed_item_ids.is_empty());
    assert!(!recovered_again.resident_paused);

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn recovery_pauses_an_idle_resident_when_a_queue_item_is_left_running() {
    let (store, path) = store("recovery-idle");
    create(&store);
    store
        .admit(&item("item-1", "prompt-1", QueueOrigin::Api, None, BASE))
        .expect("admission");
    store
        .claim_next(CHAT, BRANCH, BASE + 1)
        .expect("claim")
        .expect("running");
    // Bookkeeping can be repaired independently of the queue row. The
    // combination of an idle Resident and a running item is exactly the
    // inconsistent crash residue recovery must normalise.
    let resident = store
        .record_pass_finished(CHAT, BRANCH, BASE + 2, Some("completed"))
        .expect("record finish");
    assert_eq!(resident.state, ResidentState::Idle);
    assert_eq!(
        store
            .queue_snapshot(CHAT, BRANCH)
            .expect("snapshot")
            .running
            .as_ref()
            .map(|item| item.status),
        Some(QueueStatus::Running)
    );

    let recovered = store
        .recover_interrupted(CHAT, BRANCH, BASE + 3)
        .expect("recover idle residue");
    assert_eq!(recovered.failed_item_ids, vec!["item-1".to_owned()]);
    assert!(recovered.resident_paused);

    let resident = store
        .load_resident(CHAT, BRANCH)
        .expect("load")
        .expect("resident");
    assert_eq!(resident.state, ResidentState::Paused);
    assert_eq!(resident.pause_reason, Some(PauseReason::Interrupted));

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn replays_an_idempotency_key_with_the_original_prompt() {
    let (store, path) = store("idempotency");
    create(&store);
    let mut first = item("item-1", "prompt-1", QueueOrigin::Api, None, BASE);
    first.idempotency_key = Some("caller-key-1".into());
    let mut replay = item("item-2", "prompt-2", QueueOrigin::Api, None, BASE + 1);
    replay.idempotency_key = Some("caller-key-1".into());

    let admitted = store.admit(&first).expect("first admission");
    assert!(!admitted.duplicate);
    let replayed = store.admit(&replay).expect("replayed admission");
    assert!(replayed.duplicate);
    assert_eq!(replayed.item.item_id, "item-1");
    assert_eq!(replayed.item.prompt, "prompt for item-1");
    assert_eq!(
        store
            .queue_snapshot(CHAT, BRANCH)
            .expect("snapshot")
            .pending_count,
        1
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn stores_settings_sources_and_daily_usage() {
    let (store, path) = store("settings");
    create(&store);
    assert_eq!(
        store.stream_mode(CHAT, BRANCH).expect("mode").as_deref(),
        Some("resident")
    );

    let resident = store
        .update_resident_settings(
            CHAT,
            BRANCH,
            Some(2_500_000),
            4,
            Some("Standing check of {source}."),
            BASE + 1,
        )
        .expect("settings");
    assert_eq!(resident.daily_budget_micros, Some(2_500_000));
    assert_eq!(resident.provider_retry_limit, 4);
    assert_eq!(
        resident.prompt.as_deref(),
        Some("Standing check of {source}.")
    );
    assert_eq!(
        store
            .bump_provider_failure_streak(CHAT, BRANCH, false, BASE + 2)
            .expect("streak"),
        1
    );
    assert_eq!(
        store
            .bump_provider_failure_streak(CHAT, BRANCH, true, BASE + 3)
            .expect("reset"),
        0
    );

    let source = super::ResidentSource {
        source_id: "src-1".into(),
        chat_id: CHAT.into(),
        branch_id: BRANCH.into(),
        kind: ResidentSourceKind::Interval,
        enabled: true,
        config: json!({"intervalSeconds": 60, "jitterSeconds": 5}),
        prompt: Some("check the queue".into()),
        next_due_at_epoch_ms: Some(BASE + 60_000),
        last_fired_at_epoch_ms: None,
        created_at_epoch_ms: BASE,
    };
    store.upsert_source(&source).expect("source upsert");
    store
        .arm_interval("src-1", BASE + 120_000)
        .expect("arm interval");
    store
        .mark_source_fired("src-1", BASE + 60_000)
        .expect("mark fired");
    let sources = store.list_sources(CHAT, BRANCH).expect("list sources");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].next_due_at_epoch_ms, Some(BASE + 120_000));
    assert_eq!(sources[0].last_fired_at_epoch_ms, Some(BASE + 60_000));

    let usage = store
        .accrue_scanned_usage(&super::UsageAccrualRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            local_day: "2026-12-06".into(),
            expected_cursor_sequence: 0,
            scanned_through: 1,
            model_micros: 1200,
            tool_micros: 30,
            passes: 1,
            unpriced: false,
            at_epoch_ms: BASE + 1,
        })
        .expect("accrue")
        .expect("accrued")
        .usage;
    assert_eq!(
        (usage.model_micros, usage.tool_micros, usage.passes),
        (1200, 30, 1)
    );
    let usage = store
        .accrue_scanned_usage(&super::UsageAccrualRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            local_day: "2026-12-06".into(),
            expected_cursor_sequence: 1,
            scanned_through: 2,
            model_micros: 800,
            tool_micros: 20,
            passes: 1,
            unpriced: false,
            at_epoch_ms: BASE + 2,
        })
        .expect("accrue again")
        .expect("accrued")
        .usage;
    assert_eq!(
        (usage.model_micros, usage.tool_micros, usage.passes),
        (2000, 50, 2)
    );
    assert_eq!(
        store
            .usage_for_day(CHAT, BRANCH, "2026-12-05")
            .expect("missing day"),
        None
    );

    assert!(store.delete_source("src-1").expect("delete source"));
    assert!(
        store
            .list_sources(CHAT, BRANCH)
            .expect("sources")
            .is_empty()
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn a_resident_prompt_is_created_updated_and_cleared() {
    let (store, path) = store("prompt");
    let created = store
        .create_resident(&CreateResidentRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            title: "Nightly triage".into(),
            workflow_id: "workflow_default".into(),
            project_id: None,
            daily_budget_micros: None,
            provider_retry_limit: 10,
            prompt: Some("  Check {source} every morning.  ".into()),
            created_at_epoch_ms: BASE,
        })
        .expect("create resident");
    assert_eq!(
        created.prompt.as_deref(),
        Some("Check {source} every morning."),
        "surrounding whitespace is not part of the prompt"
    );

    let updated = store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some("Look at {paths}."), BASE + 1)
        .expect("update");
    assert_eq!(updated.prompt.as_deref(), Some("Look at {paths}."));
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .prompt
            .as_deref(),
        Some("Look at {paths}.")
    );

    // Blank text clears the setting instead of storing an empty prompt.
    let cleared = store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some("   "), BASE + 2)
        .expect("clear");
    assert_eq!(cleared.prompt, None);
    let cleared = store
        .update_resident_settings(CHAT, BRANCH, None, 10, None, BASE + 3)
        .expect("clear with none");
    assert_eq!(cleared.prompt, None);

    // The value survives a restart.
    store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some("Persisted."), BASE + 4)
        .expect("set");
    drop(store);
    let reopened = ResidentStore::open(&path).expect("reopen");
    assert_eq!(
        reopened
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .prompt
            .as_deref(),
        Some("Persisted.")
    );

    drop(reopened);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn a_resident_prompt_is_bounded_and_rejects_nul() {
    let (store, path) = store("prompt-bounds");
    create(&store);

    let too_long = "a".repeat(8 * 1024 + 1);
    let error = store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some(&too_long), BASE + 1)
        .expect_err("the 8 KiB bound is enforced");
    assert!(error.to_string().contains("at most 8192"), "{error}");
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .prompt,
        None,
        "a refused update stores nothing"
    );

    let error = store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some("broken\0text"), BASE + 2)
        .expect_err("a NUL byte is refused");
    assert!(error.to_string().contains("NUL"), "{error}");

    // Exactly 8 KiB is accepted: the bound is inclusive.
    let at_bound = "b".repeat(8 * 1024);
    store
        .update_resident_settings(CHAT, BRANCH, None, 10, Some(&at_bound), BASE + 3)
        .expect("the bound is inclusive");
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .prompt
            .as_deref(),
        Some(at_bound.as_str())
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn deleting_a_resident_chat_removes_its_operational_rows() {
    let (store, path) = store("delete-chat");
    create(&store);
    store
        .admit(&item("item-1", "prompt-1", QueueOrigin::Api, None, BASE))
        .expect("admission");
    store
        .accrue_scanned_usage(&super::UsageAccrualRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            local_day: "2026-12-06".into(),
            expected_cursor_sequence: 0,
            scanned_through: 1,
            model_micros: 10,
            tool_micros: 1,
            passes: 1,
            unpriced: false,
            at_epoch_ms: BASE + 1,
        })
        .expect("usage")
        .expect("accrued");

    let history = LocalHistoryStore::open(&path).expect("history store");
    history.delete_stream(CHAT).expect("delete Resident Chat");
    assert!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load after delete")
            .is_none()
    );
    assert_eq!(
        store
            .usage_for_day(CHAT, BRANCH, "2026-12-06")
            .expect("usage after delete"),
        None
    );
    assert_eq!(
        store
            .queue_snapshot(CHAT, BRANCH)
            .expect("snapshot")
            .pending_count,
        0
    );
    assert_eq!(
        store.stream_mode(CHAT, BRANCH).expect("mode after delete"),
        None
    );

    drop(history);
    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn opens_a_v3_database_and_creates_residents_in_place() {
    let path = temp_path("v3-upgrade");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("test directory");
    let legacy = Connection::open(&path).expect("legacy connection");
    legacy
        .execute_batch(
            "CREATE TABLE chat_streams (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, run_id TEXT NOT NULL DEFAULT '',
               head_sequence INTEGER NOT NULL, aggregate_version INTEGER NOT NULL DEFAULT 0,
               PRIMARY KEY(chat_id, branch_id)
             ) STRICT;
             INSERT INTO chat_streams(chat_id, branch_id, run_id, head_sequence, aggregate_version)
               VALUES ('chat_existing', 'main', 'chat_existing', 3, 3);
             PRAGMA user_version = 3;",
        )
        .expect("v3 schema");
    drop(legacy);

    let store = ResidentStore::open(&path).expect("upgrade to v4");
    assert_eq!(
        store.stream_mode("chat_existing", "main").expect("mode"),
        Some("chat".into())
    );
    create(&store);
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .state,
        ResidentState::Idle
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn upgrades_a_v5_database_with_the_resident_prompt_column() {
    let path = temp_path("v5-upgrade");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("test directory");
    let legacy = Connection::open(&path).expect("legacy connection");
    legacy
        .execute_batch(
            "CREATE TABLE chat_streams (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL, run_id TEXT NOT NULL DEFAULT '',
               head_sequence INTEGER NOT NULL, aggregate_version INTEGER NOT NULL DEFAULT 0,
               mode TEXT NOT NULL DEFAULT 'chat',
               PRIMARY KEY(chat_id, branch_id)
             ) STRICT;
             CREATE TABLE residents (
               chat_id TEXT NOT NULL, branch_id TEXT NOT NULL,
               title TEXT NOT NULL, workflow_id TEXT NOT NULL, project_id TEXT,
               state TEXT NOT NULL, pause_reason TEXT, pause_detail TEXT,
               provider_failure_streak INTEGER NOT NULL DEFAULT 0,
               daily_budget_micros INTEGER, provider_retry_limit INTEGER NOT NULL DEFAULT 10,
               created_at_epoch_ms INTEGER NOT NULL, updated_at_epoch_ms INTEGER NOT NULL,
               last_pass_started_at_epoch_ms INTEGER, last_pass_finished_at_epoch_ms INTEGER,
               last_pass_outcome TEXT,
               usage_cursor_sequence INTEGER NOT NULL DEFAULT 0,
               budget_warning_day TEXT, unpriced_usage INTEGER NOT NULL DEFAULT 0,
               PRIMARY KEY (chat_id, branch_id),
               FOREIGN KEY (chat_id, branch_id) REFERENCES chat_streams(chat_id, branch_id)
             ) STRICT;
             INSERT INTO chat_streams(
               chat_id, branch_id, run_id, head_sequence, aggregate_version, mode
             ) VALUES ('chat_legacy', 'main', 'chat_legacy', 4, 4, 'resident');
             INSERT INTO residents(
               chat_id, branch_id, title, workflow_id, state, provider_retry_limit,
               created_at_epoch_ms, updated_at_epoch_ms, usage_cursor_sequence
             ) VALUES ('chat_legacy', 'main', 'Legacy resident', 'workflow_default',
                       'idle', 10, 1, 1, 4);
             PRAGMA user_version = 5;",
        )
        .expect("v5 schema");
    drop(legacy);

    let store = ResidentStore::open(&path).expect("upgrade to v6");
    let record = store
        .load_resident("chat_legacy", "main")
        .expect("load")
        .expect("resident");
    assert_eq!(
        record.prompt, None,
        "an existing Resident starts with no standing prompt"
    );
    assert_eq!(
        record.usage_cursor_sequence, 4,
        "the v5 backfill is untouched"
    );

    let updated = store
        .update_resident_settings("chat_legacy", "main", None, 10, Some("After upgrade."), 2)
        .expect("the prompt column exists after the upgrade");
    assert_eq!(updated.prompt.as_deref(), Some("After upgrade."));

    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    let version: i32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, 7);
    drop(connection);
    std::fs::remove_file(path).expect("cleanup");
}

// ---------------------------------------------------------------------------
// Usage accounting: the cursor, the day, and the unpriced flag
// ---------------------------------------------------------------------------

/// Appends one committed semantic event the way the ledger would.
///
/// Accounting reads only committed evidence, so a test writes the same rows the
/// runtime commits instead of calling an accounting shortcut.
fn insert_event(path: &PathBuf, sequence: i64, kind: &str, payload: serde_json::Value) {
    let connection = Connection::open(path).expect("event connection");
    connection
        .execute(
            "INSERT INTO semantic_events(
                 event_id, chat_id, branch_id, sequence, schema_version, kind, payload
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
            rusqlite::params![
                format!("event.{sequence}"),
                CHAT,
                BRANCH,
                sequence,
                kind,
                payload.to_string()
            ],
        )
        .expect("committed event");
}

fn usage_event(model_id: Option<&str>, input: u64, output: u64) -> serde_json::Value {
    let mut payload = json!({
        "schemaVersion": 1,
        "inputTokens": input,
        "outputTokens": output,
    });
    if let Some(model_id) = model_id {
        payload["modelId"] = json!(model_id);
    }
    payload
}

fn accrue_request(
    expected_cursor_sequence: u64,
    scanned_through: u64,
    local_day: &str,
    model_micros: i64,
    passes: u32,
    unpriced: bool,
) -> super::UsageAccrualRequest {
    super::UsageAccrualRequest {
        chat_id: CHAT.into(),
        branch_id: BRANCH.into(),
        local_day: local_day.into(),
        expected_cursor_sequence,
        scanned_through,
        model_micros,
        tool_micros: 0,
        passes,
        unpriced,
        at_epoch_ms: BASE + 10,
    }
}

#[test]
fn the_scan_reads_only_the_window_after_the_cursor_and_counts_each_pass_once() {
    let (store, path) = store("usage-scan");
    create(&store);
    // One queued pass (span.usage) and one manual composer pass (message.user).
    insert_event(
        &path,
        1,
        "span.usage",
        usage_event(Some("model.chat"), 1_000, 200),
    );
    insert_event(
        &path,
        2,
        "span.usage",
        usage_event(Some("model.chat"), 500, 100),
    );
    insert_event(&path, 3, "message.user", json!({"body": "manual pass"}));
    insert_event(&path, 4, "span.content_delta", json!({"append": "ignored"}));

    let scan = store
        .scan_usage_events(CHAT, BRANCH, 0, 500)
        .expect("first scan");
    assert_eq!(scan.usage.len(), 2);
    assert_eq!(scan.usage[0].model_id.as_deref(), Some("model.chat"));
    assert_eq!(
        (scan.usage[0].input_tokens, scan.usage[0].output_tokens),
        (1_000, 200)
    );
    assert_eq!(scan.pass_starts, 1, "the manual pass is counted");
    assert_eq!(scan.scanned_through, 3, "an unrelated kind is not scanned");

    let accrued = store
        .accrue_scanned_usage(&accrue_request(
            0,
            scan.scanned_through,
            "2026-12-06",
            1_200,
            scan.pass_starts,
            false,
        ))
        .expect("accrue")
        .expect("accrued");
    assert_eq!(accrued.cursor_sequence, 3);
    assert_eq!(
        (
            accrued.usage.model_micros,
            accrued.usage.tool_micros,
            accrued.usage.passes
        ),
        (1_200, 0, 1)
    );
    assert_eq!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .usage_cursor_sequence,
        3
    );

    let rescan = store
        .scan_usage_events(CHAT, BRANCH, 3, 500)
        .expect("second scan");
    assert!(rescan.usage.is_empty());
    assert_eq!(rescan.pass_starts, 0);
    assert_eq!(
        rescan.scanned_through, 3,
        "an empty window keeps the cursor"
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn a_stale_expectation_never_counts_the_same_usage_twice() {
    let (store, path) = store("usage-stale");
    create(&store);
    insert_event(
        &path,
        1,
        "span.usage",
        usage_event(Some("model.chat"), 1_000, 0),
    );

    store
        .accrue_scanned_usage(&accrue_request(0, 1, "2026-12-06", 1_000, 1, false))
        .expect("accrue")
        .expect("accrued");

    // A second caller that scanned from the old cursor (for example a restart
    // between the read and the write) must not add the same money again.
    let stale = store
        .accrue_scanned_usage(&accrue_request(0, 1, "2026-12-06", 1_000, 1, false))
        .expect("stale accrual is refused, not an error");
    assert_eq!(stale, None);
    let usage = store
        .usage_for_day(CHAT, BRANCH, "2026-12-06")
        .expect("usage")
        .expect("row");
    assert_eq!((usage.model_micros, usage.passes), (1_000, 1));

    // A cursor that would move backwards is a programming error, not silence.
    assert!(
        store
            .accrue_scanned_usage(&accrue_request(1, 0, "2026-12-06", 0, 0, false))
            .is_err()
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn the_warning_is_claimed_once_per_day_and_the_day_rollover_clears_the_flags() {
    let (store, path) = store("usage-day");
    create(&store);
    insert_event(&path, 1, "span.usage", usage_event(None, 10, 10));

    let accrued = store
        .accrue_scanned_usage(&accrue_request(0, 1, "2026-12-06", 0, 1, true))
        .expect("accrue")
        .expect("accrued");
    assert!(accrued.day_reset);
    assert!(
        store
            .load_resident(CHAT, BRANCH)
            .expect("load")
            .expect("resident")
            .unpriced_usage,
        "a usage row with no model price marks the day unpriced"
    );
    assert!(
        store
            .claim_budget_warning(CHAT, BRANCH, "2026-12-06", BASE + 20)
            .expect("claim")
    );
    assert!(
        !store
            .claim_budget_warning(CHAT, BRANCH, "2026-12-06", BASE + 21)
            .expect("second claim"),
        "the warning belongs to one local day"
    );

    // A new local day starts a new usage row and clears both per-day flags.
    insert_event(
        &path,
        2,
        "span.usage",
        usage_event(Some("model.chat"), 10, 10),
    );
    let second = store
        .accrue_scanned_usage(&accrue_request(1, 2, "2026-12-07", 20, 1, false))
        .expect("accrue the next day")
        .expect("accrued");
    assert!(second.day_reset);
    assert_eq!(second.usage.local_day, "2026-12-07");
    let record = store
        .load_resident(CHAT, BRANCH)
        .expect("load")
        .expect("resident");
    assert!(!record.unpriced_usage);
    assert_eq!(record.budget_warning_day, None);
    assert!(
        store
            .claim_budget_warning(CHAT, BRANCH, "2026-12-07", BASE + 30)
            .expect("claim the new day")
    );
    assert_eq!(
        store
            .usage_for_day(CHAT, BRANCH, "2026-12-06")
            .expect("yesterday")
            .expect("row")
            .model_micros,
        0,
        "yesterday keeps its own row and is not rewritten"
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn restart_copies_configuration_sources_and_today_usage_and_supersedes_the_old_run() {
    let (store, path) = store("restart");
    store
        .create_resident(&CreateResidentRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            title: "Nightly triage".into(),
            workflow_id: "workflow_default".into(),
            project_id: Some("project_one".into()),
            daily_budget_micros: Some(5_000_000),
            provider_retry_limit: 3,
            prompt: Some("Triage the overnight queue.".into()),
            created_at_epoch_ms: BASE,
        })
        .expect("create resident");
    let interval = store
        .upsert_source(&super::ResidentSource {
            source_id: "src-interval".into(),
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            kind: ResidentSourceKind::Interval,
            enabled: true,
            config: json!({"intervalSeconds": 900, "jitterSeconds": 0}),
            prompt: Some("Timer prompt".into()),
            next_due_at_epoch_ms: Some(BASE + 900_000),
            last_fired_at_epoch_ms: Some(BASE - 1000),
            created_at_epoch_ms: BASE,
        })
        .expect("interval source");
    store
        .upsert_source(&super::ResidentSource {
            source_id: "src-api".into(),
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            kind: ResidentSourceKind::Api,
            enabled: false,
            config: json!({}),
            prompt: None,
            next_due_at_epoch_ms: None,
            last_fired_at_epoch_ms: None,
            created_at_epoch_ms: BASE + 1,
        })
        .expect("api source");
    store
        .admit(&item(
            "item-pending",
            "prompt-pending",
            QueueOrigin::Interval,
            None,
            BASE + 2,
        ))
        .expect("pending item");
    store
        .accrue_scanned_usage(&super::UsageAccrualRequest {
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            local_day: "2026-12-07".into(),
            expected_cursor_sequence: 0,
            scanned_through: 0,
            model_micros: 1_250_000,
            tool_micros: 250_000,
            passes: 4,
            unpriced: true,
            at_epoch_ms: BASE + 3,
        })
        .expect("usage accrual");
    assert!(
        store
            .claim_budget_warning(CHAT, BRANCH, "2026-12-07", BASE + 4)
            .expect("warning marker")
    );
    store
        .set_resident_state(
            CHAT,
            BRANCH,
            ResidentState::Paused,
            Some(PauseReason::User),
            None,
            BASE + 5,
        )
        .expect("pause before restart");

    let outcome = store
        .restart_resident(&super::RestartResidentRequest {
            old_chat_id: CHAT.into(),
            old_branch_id: BRANCH.into(),
            new_chat_id: "chat_resident_next".into(),
            new_branch_id: BRANCH.into(),
            source_ids: vec![
                super::ResidentSourceIdMapping {
                    old_source_id: interval.source_id.clone(),
                    new_source_id: "src-interval-next".into(),
                },
                super::ResidentSourceIdMapping {
                    old_source_id: "src-api".into(),
                    new_source_id: "src-api-next".into(),
                },
            ],
            local_day: "2026-12-07".into(),
            at_epoch_ms: BASE + 10,
        })
        .expect("restart");
    assert_eq!(outcome.dropped_items, 1);

    let next = &outcome.resident;
    assert_eq!(next.chat_id, "chat_resident_next");
    assert_eq!(next.title, "Nightly triage");
    assert_eq!(next.workflow_id, "workflow_default");
    assert_eq!(next.project_id.as_deref(), Some("project_one"));
    assert_eq!(next.prompt.as_deref(), Some("Triage the overnight queue."));
    assert_eq!(next.daily_budget_micros, Some(5_000_000));
    assert_eq!(next.provider_retry_limit, 3);
    assert_eq!(next.state, ResidentState::Idle);
    assert_eq!(next.pause_reason, None);
    assert_eq!(next.provider_failure_streak, 0);
    assert_eq!(next.last_pass_started_at_epoch_ms, None);
    assert_eq!(next.last_pass_finished_at_epoch_ms, None);
    assert_eq!(next.usage_cursor_sequence, 0);
    assert_eq!(next.budget_warning_day.as_deref(), Some("2026-12-07"));
    assert!(next.unpriced_usage);
    assert_eq!(next.created_at_epoch_ms, BASE + 10);

    assert_eq!(outcome.sources.len(), 2);
    let copied_interval = outcome
        .sources
        .iter()
        .find(|source| source.source_id == "src-interval-next")
        .expect("interval copy");
    assert_eq!(copied_interval.kind, ResidentSourceKind::Interval);
    assert_eq!(copied_interval.config, interval.config);
    assert_eq!(copied_interval.prompt.as_deref(), Some("Timer prompt"));
    assert!(copied_interval.enabled);
    assert_eq!(
        copied_interval.next_due_at_epoch_ms, None,
        "a restart arms on the next tick instead of firing"
    );
    assert_eq!(copied_interval.last_fired_at_epoch_ms, None);
    let copied_api = outcome
        .sources
        .iter()
        .find(|source| source.source_id == "src-api-next")
        .expect("api copy");
    assert!(!copied_api.enabled, "the disabled flag is copied");
    assert_eq!(copied_api.chat_id, "chat_resident_next");

    let usage = store
        .usage_for_day("chat_resident_next", BRANCH, "2026-12-07")
        .expect("new usage")
        .expect("today's row follows the Resident");
    assert_eq!(usage.model_micros, 1_250_000);
    assert_eq!(usage.tool_micros, 250_000);
    assert_eq!(usage.passes, 4);

    let old = store
        .load_resident(CHAT, BRANCH)
        .expect("old resident")
        .expect("old row");
    assert_eq!(old.state, ResidentState::Superseded);
    assert!(old.prompt.is_some(), "history keeps its own settings");
    for source in store.list_sources(CHAT, BRANCH).expect("old sources") {
        assert!(!source.enabled, "a superseded run disables its sources");
    }
    assert_eq!(
        store
            .get_prompt(CHAT, "prompt-pending")
            .expect("old prompt")
            .expect("old prompt row")
            .status,
        QueueStatus::Dropped
    );
    assert_eq!(
        store
            .stream_mode("chat_resident_next", BRANCH)
            .expect("new stream mode"),
        Some("resident".into())
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn restart_refuses_an_incomplete_or_duplicated_source_mapping_atomically() {
    let (store, path) = store("restart-mapping");
    create(&store);
    store
        .upsert_source(&super::ResidentSource {
            source_id: "src-1".into(),
            chat_id: CHAT.into(),
            branch_id: BRANCH.into(),
            kind: ResidentSourceKind::Api,
            enabled: true,
            config: json!({}),
            prompt: None,
            next_due_at_epoch_ms: None,
            last_fired_at_epoch_ms: None,
            created_at_epoch_ms: BASE,
        })
        .expect("source");

    let request = |source_ids: Vec<super::ResidentSourceIdMapping>| super::RestartResidentRequest {
        old_chat_id: CHAT.into(),
        old_branch_id: BRANCH.into(),
        new_chat_id: "chat_restart_next".into(),
        new_branch_id: BRANCH.into(),
        source_ids,
        local_day: "2026-12-07".into(),
        at_epoch_ms: BASE + 10,
    };

    let incomplete = store
        .restart_resident(&request(Vec::new()))
        .expect_err("an incomplete mapping is refused");
    assert!(
        matches!(
            incomplete,
            super::super::StoreError::ResidentSourceMappingInvalid { .. }
        ),
        "{incomplete}"
    );
    let duplicated = store
        .restart_resident(&request(vec![
            super::ResidentSourceIdMapping {
                old_source_id: "src-1".into(),
                new_source_id: "src-next".into(),
            },
            super::ResidentSourceIdMapping {
                old_source_id: "src-1".into(),
                new_source_id: "src-next-2".into(),
            },
        ]))
        .expect_err("a duplicated mapping is refused");
    assert!(
        matches!(
            duplicated,
            super::super::StoreError::ResidentSourceMappingInvalid { .. }
        ),
        "{duplicated}"
    );

    let old = store
        .load_resident(CHAT, BRANCH)
        .expect("old resident")
        .expect("old row");
    assert_eq!(old.state, ResidentState::Idle, "nothing was written");
    assert!(
        store
            .load_resident("chat_restart_next", BRANCH)
            .expect("new resident")
            .is_none()
    );
    assert_eq!(
        store
            .stream_mode("chat_restart_next", BRANCH)
            .expect("new stream"),
        None,
        "a refused restart leaves no stream behind"
    );
    assert!(
        store
            .list_sources(CHAT, BRANCH)
            .expect("old sources")
            .iter()
            .all(|source| source.enabled)
    );

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

#[test]
fn accepts_the_v2_schedule_and_the_legacy_interval_config() {
    let (store, path) = store("schedule");
    create(&store);
    let source = |config: serde_json::Value| super::ResidentSource {
        source_id: "src-1".into(),
        chat_id: CHAT.into(),
        branch_id: BRANCH.into(),
        kind: ResidentSourceKind::Interval,
        enabled: true,
        config,
        prompt: None,
        next_due_at_epoch_ms: None,
        last_fired_at_epoch_ms: None,
        created_at_epoch_ms: BASE,
    };

    // Both shapes are accepted and read back exactly as written: the store
    // validates, and the evaluator is what normalizes a stored row.
    for config in [
        json!({"intervalSeconds": 900, "jitterSeconds": 5}),
        json!({"schedule": {"kind": "every", "value": 15, "unit": "minutes"}}),
        json!({"schedule": {"kind": "daily", "at": "03:15"}}),
    ] {
        let stored = store
            .upsert_source(&source(config.clone()))
            .expect("a valid interval config");
        assert_eq!(stored.config, config);
    }

    // A malformed schedule names the field that carries the fault.
    for (config, field) in [
        (json!({"intervalSeconds": 5}), "config.intervalSeconds"),
        (
            json!({"schedule": {"kind": "daily", "at": "25:00"}}),
            "config.schedule.at",
        ),
        (
            json!({"schedule": {"kind": "every", "value": 1, "unit": "weeks"}}),
            "config.schedule.unit",
        ),
        (
            json!({"schedule": {"kind": "every", "value": 15, "unit": "minutes"}, "jitterSeconds": 31}),
            "config.jitterSeconds",
        ),
        (
            json!({"intervalSeconds": 60, "schedule": {"kind": "daily", "at": "03:15"}}),
            "config.schedule",
        ),
    ] {
        let error = store
            .upsert_source(&source(config.clone()))
            .expect_err("a malformed interval config is refused");
        let message = error.to_string();
        assert!(message.contains(field), "{field}: {message}");
    }

    drop(store);
    std::fs::remove_file(path).expect("cleanup");
}

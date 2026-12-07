//! Real-TCP tests for the local Resident API.
//!
//! Every test drives the listener over a socket on an ephemeral port: nothing is
//! mocked between the request line and the queue row, and nothing calls a route
//! function directly. The pass itself runs the hermetic test pipeline.
//!
//! Ports: the registry binds port 0 in these tests, so a developer machine that
//! already runs Aworkit on 8765 never collides with the suite.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use aworkit_local_store::{
    NewQueueItem, PauseReason, QueueOrigin, QueueStatus, ResidentState, now_epoch_ms,
};
use aworkit_protocol::StableId;
use aworkit_trusted_core::MemoryCredentialStore;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::super::super::dto::{ProviderCommitInput, SettingsCommitInput, UiCommandInput};
use super::super::super::super::pipeline::{
    WorkflowExecutionRequestV1, WorkflowExecutionResultV1, WorkflowExecutionStatusV1,
};
use super::super::super::super::service::DesktopRuntime;
use super::super::super::ResidentSupervisor;
use super::super::super::types::RESIDENT_BRANCH_ID;
use super::{DEFAULT_API_PORT, RETAINED_TERMINAL_PROMPTS};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn open() -> (TempDir, DesktopRuntime) {
    let root = TempDir::new().expect("temporary profile");
    let runtime = DesktopRuntime::open_with_credential_store(
        root.path(),
        Arc::new(MemoryCredentialStore::default()),
    )
    .expect("desktop runtime");
    (root, runtime)
}

/// Configures the provider/model Settings a first pass freezes its context from.
fn configure(runtime: &mut DesktopRuntime) {
    runtime
        .settings_commit(SettingsCommitInput {
            command_id: "settings.resident.api".into(),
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

/// Creates one Resident with the given initial sources and returns its Chat ID.
fn create_resident(runtime: &mut DesktopRuntime, command_id: &str, sources: Value) -> String {
    runtime
        .command(command(
            command_id,
            "new_resident",
            None,
            json!({
                "title": "API resident",
                "workflowId": "workflow.simple-chat",
                "sources": sources,
            }),
        ))
        .expect("create Resident");
    runtime.snapshot(u64::MAX).expect("snapshot").chat.chat_id
}

/// Creates a Resident whose only source is the API.
fn create_api_resident(runtime: &mut DesktopRuntime) -> String {
    create_resident(
        runtime,
        "cmd.resident.api.create",
        json!([{ "kind": "api", "config": {} }]),
    )
}

/// A successful pipeline result for one real command request.
fn fixture_result(request: &WorkflowExecutionRequestV1, text: &str) -> WorkflowExecutionResultV1 {
    let id = |value: &str| StableId::parse(value.to_owned()).expect("fixture id");
    WorkflowExecutionResultV1 {
        request_id: request.request_id.clone(),
        chat_id: request.chat_id.clone(),
        run_id: request.run_id.clone(),
        snapshot_id: id("snapshot.resident.api"),
        snapshot_hash: format!("sha256:{}", "1".repeat(64)),
        authority_manifest_id: id("manifest.resident.api"),
        worker_invocation_id: id("invocation.worker.api"),
        broker_invocation_id: id("invocation.broker.api"),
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

/// Waits for a real background condition, with a deadline instead of a hang.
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
        assert!(Instant::now() < deadline, "the condition was never reached");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Starts the listener on an ephemeral port and returns the bound address.
fn start_listener(runtime: &Arc<Mutex<DesktopRuntime>>) -> SocketAddr {
    {
        let core = runtime.lock().expect("runtime lock");
        core.http.listen_on_ephemeral_port();
    }
    let supervisor = ResidentSupervisor::new(Arc::clone(runtime));
    supervisor.tick().expect("dispatch tick");
    let core = runtime.lock().expect("runtime lock");
    core.http
        .bound_address()
        .expect("the API listener is bound")
}

fn bound_address(runtime: &Arc<Mutex<DesktopRuntime>>) -> Option<SocketAddr> {
    runtime.lock().expect("runtime lock").http.bound_address()
}

fn tick(runtime: &Arc<Mutex<DesktopRuntime>>) {
    ResidentSupervisor::new(Arc::clone(runtime))
        .tick()
        .expect("dispatch tick");
}

// ---------------------------------------------------------------------------
// A minimal HTTP client, so the tests exercise real request bytes
// ---------------------------------------------------------------------------

struct HttpResponse {
    status: u16,
    body: Value,
}

fn get(address: SocketAddr, path: &str) -> HttpResponse {
    send(address, "GET", path, None, None)
}

fn post_json(address: SocketAddr, path: &str, body: &str) -> HttpResponse {
    send(address, "POST", path, Some("application/json"), Some(body))
}

fn delete(address: SocketAddr, path: &str) -> HttpResponse {
    send(address, "DELETE", path, None, None)
}

fn send(
    address: SocketAddr,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(address).expect("connect to the listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\n");
    if let Some(content_type) = content_type {
        request.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("Connection: close\r\n\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream
        .write_all(request.as_bytes())
        .expect("write the request");
    stream.flush().expect("flush the request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the answer");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status_line = head.lines().next().expect("a status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("unreadable status line {status_line:?}"));
    let body = if body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body).unwrap_or_else(|error| panic!("unreadable JSON body: {error}"))
    };
    HttpResponse { status, body }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

#[test]
fn the_port_is_the_documented_loopback_default() {
    assert_eq!(DEFAULT_API_PORT, 8765);
}

#[test]
fn health_and_the_resident_listing_answer_over_tcp() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let health = get(address, "/v1/health");
    assert_eq!(health.status, 200);
    assert_eq!(health.body["ok"], true);
    assert_eq!(health.body["residents"], 1);
    assert!(
        health.body["version"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "the version is reported"
    );

    let listed = get(address, "/v1/residents");
    assert_eq!(listed.status, 200);
    let residents = listed.body["residents"].as_array().expect("a list");
    assert_eq!(residents.len(), 1);
    assert_eq!(residents[0]["id"], chat_id);
    assert_eq!(residents[0]["title"], "API resident");
    assert_eq!(residents[0]["state"], "idle");
    assert_eq!(residents[0]["pauseReason"], Value::Null);
    assert_eq!(residents[0]["queueDepth"], 0);
    assert!(
        residents[0]["nextWakeAt"].is_null(),
        "an api source has no clock"
    );

    // An unknown path, a wrong method and a traversal-shaped identifier are all
    // refused without reaching the store.
    assert_eq!(get(address, "/v1/nothing").status, 404);
    assert_eq!(send(address, "PUT", "/v1/health", None, None).status, 405);
    assert_eq!(post_json(address, "/v1/health", "{}").status, 405);
    let traversal = get(address, "/v1/residents/../prompts/prompt.x");
    assert_eq!(traversal.status, 400);
    assert_eq!(traversal.body["code"], "bad_request");
}

#[test]
fn a_posted_prompt_is_queued_then_runs_and_reports_its_result() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = create_api_resident(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "api answer")));
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let accepted = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "Summarize the inbox."}).to_string(),
    );
    assert_eq!(accepted.status, 202);
    assert_eq!(accepted.body["status"], "pending");
    assert_eq!(accepted.body["queueDepth"], 1);
    assert!(accepted.body["duplicate"].is_null(), "not a replay");
    let prompt_id = accepted.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();

    let queued = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(queued.status, 200);
    assert_eq!(queued.body["depth"], 1);
    assert!(queued.body["running"].is_null());
    assert_eq!(queued.body["items"][0]["promptId"], prompt_id);
    assert_eq!(queued.body["items"][0]["origin"], "api");
    assert!(
        queued.body["items"][0]["promptPreview"]
            .as_str()
            .is_some_and(|preview| preview.contains("Summarize the inbox."))
    );

    tick(&runtime);
    wait_until(&runtime, |core| {
        core.residents
            .get_prompt(&chat_id, &prompt_id)
            .ok()
            .flatten()
            .is_some_and(|item| item.status == QueueStatus::Completed)
    });

    let finished = get(
        address,
        &format!("/v1/residents/{chat_id}/prompts/{prompt_id}"),
    );
    assert_eq!(finished.status, 200);
    assert_eq!(finished.body["status"], "completed");
    assert_eq!(finished.body["result"], "api answer");
    assert!(finished.body["error"].is_null());
    assert!(finished.body["supersededBy"].is_null());
    assert!(finished.body["startedAt"].as_i64().is_some());
    assert!(finished.body["finishedAt"].as_i64().is_some());

    let drained = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(drained.body["depth"], 0);
    assert!(drained.body["running"].is_null());
}

#[test]
fn unknown_residents_and_unknown_prompts_are_404_and_a_paused_resident_is_409() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let unknown = post_json(
        address,
        "/v1/residents/chat.absent/prompts",
        &json!({"prompt": "hello"}).to_string(),
    );
    assert_eq!(unknown.status, 404);
    assert_eq!(unknown.body["code"], "not_found");

    assert_eq!(
        get(
            address,
            &format!("/v1/residents/{chat_id}/prompts/prompt.absent")
        )
        .status,
        404
    );
    assert_eq!(get(address, "/v1/residents/chat.absent/queue").status, 404);

    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.pause",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause");

    let refused = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "hello"}).to_string(),
    );
    assert_eq!(refused.status, 409);
    assert_eq!(refused.body["state"], "paused");
    assert_eq!(refused.body["code"], "not_accepting");
}

#[test]
fn a_paused_resident_keeps_the_api_up_and_answers_409() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.pause-keeps-api",
            "resident_pause",
            Some(&chat_id),
            json!({}),
        ))
        .expect("pause");

    // Pausing suspends dispatch. It must not take the API away: the listener
    // still answers, lists the Resident and refuses a prompt with its state.
    tick(&runtime);
    assert_eq!(
        bound_address(&runtime),
        Some(address),
        "a pause never stops the listener"
    );
    assert_eq!(
        runtime
            .lock()
            .expect("runtime lock")
            .resident_snapshot(&chat_id)
            .expect("snapshot")
            .api_address,
        Some(format!("http://{address}"))
    );

    let health = get(address, "/v1/health");
    assert_eq!(health.status, 200);
    let listed = get(address, "/v1/residents");
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body["residents"][0]["id"], chat_id);
    assert_eq!(listed.body["residents"][0]["state"], "paused");
    assert_eq!(listed.body["residents"][0]["pauseReason"], "user");

    let refused = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "while paused"}).to_string(),
    );
    assert_eq!(refused.status, 409);
    assert_eq!(refused.body["state"], "paused");
    assert_eq!(refused.body["code"], "not_accepting");

    // Resuming accepts prompts again over the same socket.
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.resume-keeps-api",
            "resident_resume",
            Some(&chat_id),
            json!({}),
        ))
        .expect("resume");
    tick(&runtime);
    assert_eq!(bound_address(&runtime), Some(address));
    let accepted = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "after resume"}).to_string(),
    );
    assert_eq!(accepted.status, 202);
}

#[test]
fn a_full_queue_is_refused_with_429() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    // The pending depth is bounded at 100 (specification §4).
    {
        let core = runtime.lock().expect("runtime lock");
        for index in 0..100 {
            core.residents
                .admit(&NewQueueItem {
                    item_id: format!("queue.fill.{index:03}"),
                    chat_id: chat_id.clone(),
                    branch_id: RESIDENT_BRANCH_ID.into(),
                    source_id: None,
                    origin: QueueOrigin::Interval,
                    group_key: None,
                    prompt: format!("filler {index}"),
                    payload: json!({}),
                    prompt_id: None,
                    idempotency_key: None,
                    callback_url: None,
                    created_at_epoch_ms: 1_000 + index,
                })
                .expect("fill the queue");
        }
    }

    let refused = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "one too many"}).to_string(),
    );
    assert_eq!(refused.status, 429);
    assert_eq!(refused.body["code"], "queue_full");
    assert!(
        refused.body["error"]
            .as_str()
            .is_some_and(|message| message.contains("100")),
        "the bound is named"
    );
}

#[test]
fn an_idempotency_replay_returns_the_original_prompt() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let body = json!({"prompt": "Nightly report", "idempotencyKey": "caller-key-1"}).to_string();
    let first = post_json(address, &format!("/v1/residents/{chat_id}/prompts"), &body);
    assert_eq!(first.status, 202);
    let prompt_id = first.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();

    let replay = post_json(address, &format!("/v1/residents/{chat_id}/prompts"), &body);
    assert_eq!(replay.status, 202);
    assert_eq!(replay.body["duplicate"], true);
    assert_eq!(replay.body["promptId"], prompt_id);
    assert_eq!(replay.body["status"], "pending");
    assert_eq!(replay.body["queueDepth"], 1, "a replay inserts nothing");

    let queued = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(queued.body["depth"], 1);
}

#[test]
fn identical_prompts_without_an_idempotency_key_are_distinct() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let body = json!({"prompt": "identical text"}).to_string();
    let first = post_json(address, &format!("/v1/residents/{chat_id}/prompts"), &body);
    let second = post_json(address, &format!("/v1/residents/{chat_id}/prompts"), &body);
    assert_eq!(first.status, 202);
    assert_eq!(second.status, 202);
    assert_ne!(first.body["promptId"], second.body["promptId"]);
    assert_eq!(second.body["queueDepth"], 2);
}

#[test]
fn a_group_key_supersedes_the_earlier_pending_prompt() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let first = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "first reading", "groupKey": "sensor"}).to_string(),
    );
    assert_eq!(first.status, 202);
    let first_prompt = first.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();

    let second = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "second reading", "groupKey": "sensor"}).to_string(),
    );
    assert_eq!(second.status, 202);
    assert_eq!(
        second.body["queueDepth"], 1,
        "only one member of a group waits"
    );

    let superseded = get(
        address,
        &format!("/v1/residents/{chat_id}/prompts/{first_prompt}"),
    );
    assert_eq!(superseded.status, 200);
    assert_eq!(superseded.body["status"], "superseded");
    assert!(
        superseded.body["supersededBy"].is_string(),
        "the report names the newer item"
    );

    let queued = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(queued.body["depth"], 1);
}

#[test]
fn deleting_by_origin_drops_only_pending_items_of_that_origin() {
    let (_root, mut runtime) = open();
    let chat_id = create_resident(
        &mut runtime,
        "cmd.resident.api.mixed",
        json!([
            { "kind": "api", "config": {} },
            { "kind": "interval", "config": { "intervalSeconds": 600 } }
        ]),
    );
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    let accepted = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({"prompt": "api prompt"}).to_string(),
    );
    let api_prompt = accepted.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();
    {
        let core = runtime.lock().expect("runtime lock");
        core.residents
            .admit(&NewQueueItem {
                item_id: "queue.interval.1".into(),
                chat_id: chat_id.clone(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                source_id: None,
                origin: QueueOrigin::Interval,
                group_key: None,
                prompt: "interval prompt".into(),
                payload: json!({}),
                prompt_id: None,
                idempotency_key: None,
                callback_url: None,
                created_at_epoch_ms: now_epoch_ms(),
            })
            .expect("admit an interval prompt");
    }

    assert_eq!(
        delete(
            address,
            &format!("/v1/residents/{chat_id}/queue?origin=bogus")
        )
        .status,
        400
    );
    let dropped = delete(
        address,
        &format!("/v1/residents/{chat_id}/queue?origin=api"),
    );
    assert_eq!(dropped.status, 200);
    assert_eq!(dropped.body["dropped"], 1);

    let queued = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(queued.body["depth"], 1);
    assert_eq!(queued.body["items"][0]["origin"], "interval");
    let dropped_prompt = get(
        address,
        &format!("/v1/residents/{chat_id}/prompts/{api_prompt}"),
    );
    assert_eq!(dropped_prompt.body["status"], "dropped");

    // A running pass is never touched, whatever origin is asked for.
    runtime
        .lock()
        .expect("runtime lock")
        .residents
        .claim_next(&chat_id, RESIDENT_BRANCH_ID, now_epoch_ms())
        .expect("claim")
        .expect("the interval prompt was claimed");
    let while_running = delete(
        address,
        &format!("/v1/residents/{chat_id}/queue?origin=interval"),
    );
    assert_eq!(while_running.body["dropped"], 0);
    let core = runtime.lock().expect("runtime lock");
    assert_eq!(
        core.residents
            .get_item("queue.interval.1")
            .expect("queue row")
            .expect("queue row")
            .status,
        QueueStatus::Running
    );
}

#[test]
fn bodies_media_types_and_fields_are_bounded() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);
    let path = format!("/v1/residents/{chat_id}/prompts");

    let huge = format!("{{\"prompt\":\"{}\"}}", "a".repeat(300 * 1024));
    let refused = post_json(address, &path, &huge);
    assert_eq!(refused.status, 413);
    assert_eq!(refused.body["code"], "payload_too_large");

    let wrong_type = send(
        address,
        "POST",
        &path,
        Some("text/plain"),
        Some("{\"prompt\":\"hello\"}"),
    );
    assert_eq!(wrong_type.status, 415);
    assert_eq!(wrong_type.body["code"], "unsupported_media_type");

    let malformed = post_json(address, &path, "{not json");
    assert_eq!(malformed.status, 400);

    let unknown_field = post_json(
        address,
        &path,
        &json!({"prompt": "x", "run": "tool"}).to_string(),
    );
    assert_eq!(unknown_field.status, 400);

    let empty = post_json(address, &path, &json!({"prompt": "   "}).to_string());
    assert_eq!(empty.status, 400);

    let bad_metadata = post_json(
        address,
        &path,
        &json!({"prompt": "x", "metadata": [1, 2]}).to_string(),
    );
    assert_eq!(bad_metadata.status, 400);
}

#[test]
fn a_callback_url_this_build_cannot_reach_is_refused_at_admission() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);
    let path = format!("/v1/residents/{chat_id}/prompts");

    let https = post_json(
        address,
        &path,
        &json!({"prompt": "x", "callbackUrl": "https://example.invalid/done"}).to_string(),
    );
    assert_eq!(https.status, 400);
    assert!(
        https.body["error"]
            .as_str()
            .is_some_and(|message| message.contains("https://") && message.contains("v1")),
        "{:?}",
        https.body["error"]
    );

    let other_scheme = post_json(
        address,
        &path,
        &json!({"prompt": "x", "callbackUrl": "ftp://example.invalid/done"}).to_string(),
    );
    assert_eq!(other_scheme.status, 400);

    let no_host = post_json(
        address,
        &path,
        &json!({"prompt": "x", "callbackUrl": "http://"}).to_string(),
    );
    assert_eq!(no_host.status, 400);

    // Nothing was admitted by a refused request.
    let queued = get(address, &format!("/v1/residents/{chat_id}/queue"));
    assert_eq!(queued.body["depth"], 0);

    // A plain http:// target is still accepted.
    let accepted = post_json(
        address,
        &path,
        &json!({"prompt": "x", "callbackUrl": "http://127.0.0.1:9/done"}).to_string(),
    );
    assert_eq!(accepted.status, 202);
}

#[test]
fn results_are_retained_to_the_documented_window() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let core = &mut runtime;
    for index in 0..5u32 {
        core.residents
            .admit(&NewQueueItem {
                item_id: format!("queue.retain.{index}"),
                chat_id: chat_id.clone(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                source_id: None,
                origin: QueueOrigin::Api,
                group_key: None,
                prompt: format!("prompt {index}"),
                payload: json!({}),
                prompt_id: Some(format!("prompt.retain.{index}")),
                idempotency_key: None,
                callback_url: None,
                created_at_epoch_ms: 1_000 + i64::from(index),
            })
            .expect("admit");
        core.residents
            .claim_next(&chat_id, RESIDENT_BRANCH_ID, 10_000 + i64::from(index))
            .expect("claim")
            .expect("claimed");
        core.residents
            .finish_item(
                &format!("queue.retain.{index}"),
                QueueStatus::Completed,
                Some("done"),
                None,
                None,
                20_000 + i64::from(index),
            )
            .expect("finish");
        core.residents
            .set_resident_state(
                &chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Idle,
                None,
                None,
                30_000,
            )
            .expect("idle again");
    }

    let removed = core
        .residents
        .prune_terminal(
            &chat_id,
            RESIDENT_BRANCH_ID,
            3,
            7 * 24 * 60 * 60 * 1000,
            40_000,
        )
        .expect("prune");
    assert_eq!(removed, 2, "the two oldest settled prompts are removed");
    assert!(
        core.residents
            .get_item("queue.retain.0")
            .expect("row")
            .is_none()
    );
    assert!(
        core.residents
            .get_item("queue.retain.4")
            .expect("row")
            .is_some()
    );

    // The age bound ends the window earlier when it is reached first.
    let removed = core
        .residents
        .prune_terminal(
            &chat_id,
            RESIDENT_BRANCH_ID,
            RETAINED_TERMINAL_PROMPTS,
            1,
            40_000,
        )
        .expect("prune by age");
    assert_eq!(removed, 3, "every row older than a millisecond goes");
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[test]
fn the_listener_follows_the_api_sources_and_publishes_its_address() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let other = create_resident(
        &mut runtime,
        "cmd.resident.api.second",
        json!([{ "kind": "api", "config": {} }]),
    );
    let runtime = Arc::new(Mutex::new(runtime));

    assert!(
        runtime
            .lock()
            .expect("runtime lock")
            .resident_snapshot(&chat_id)
            .expect("snapshot")
            .api_address
            .is_none(),
        "no listener before the first tick"
    );

    let address = start_listener(&runtime);
    let snapshot = runtime
        .lock()
        .expect("runtime lock")
        .resident_snapshot(&chat_id)
        .expect("snapshot");
    assert_eq!(snapshot.api_address, Some(format!("http://{address}")));

    // A second tick never binds a second listener.
    tick(&runtime);
    assert_eq!(bound_address(&runtime), Some(address));
    assert_eq!(get(address, "/v1/health").status, 200);

    // One listener serves every Resident that wants it, and editing a source
    // never rebinds the socket: the binding is global, not per source.
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.edit",
            "resident_source_upsert",
            Some(&chat_id),
            json!({
                "sourceId": snapshot.sources[0].source_id,
                "kind": "api",
                "config": {},
                "prompt": "an edited prompt changes nothing about the socket"
            }),
        ))
        .expect("edit the api source");
    tick(&runtime);
    assert_eq!(
        bound_address(&runtime),
        Some(address),
        "an edit never rebinds"
    );
    let listed = get(address, "/v1/residents");
    assert!(
        listed.body["residents"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2 && rows.iter().any(|row| row["id"] == other)),
        "one listener serves both Residents"
    );

    // Disabling one Resident's api source keeps the socket alive for the other.
    let source_id = snapshot.sources[0].source_id.clone();
    let other_source_id = runtime
        .lock()
        .expect("runtime lock")
        .resident_snapshot(&other)
        .expect("snapshot")
        .sources[0]
        .source_id
        .clone();
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.disable",
            "resident_source_upsert",
            Some(&chat_id),
            json!({ "sourceId": source_id, "kind": "api", "config": {}, "enabled": false }),
        ))
        .expect("disable the api source");
    tick(&runtime);
    assert_eq!(
        bound_address(&runtime),
        Some(address),
        "the other Resident still wants it"
    );

    // With no enabled api source left, the listener stops.
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.disable.second",
            "resident_source_upsert",
            Some(&other),
            json!({ "sourceId": other_source_id, "kind": "api", "config": {}, "enabled": false }),
        ))
        .expect("disable the second api source");
    tick(&runtime);
    assert_eq!(bound_address(&runtime), None);
    assert!(
        runtime
            .lock()
            .expect("runtime lock")
            .resident_snapshot(&chat_id)
            .expect("snapshot")
            .api_address
            .is_none()
    );

    // Re-enabling it binds again.
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.enable",
            "resident_source_upsert",
            Some(&chat_id),
            json!({ "sourceId": source_id, "kind": "api", "config": {}, "enabled": true }),
        ))
        .expect("enable the api source");
    let rebound = start_listener_again(&runtime);
    assert!(rebound.is_some(), "the listener came back");

    // Dropping the runtime joins the listener thread and frees the socket.
    let address = bound_address(&runtime).expect("bound");
    drop(runtime);
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_err(),
        "the socket is closed with the runtime"
    );
}

#[test]
fn a_completed_resident_stops_the_api_because_its_sources_are_disabled() {
    let (_root, mut runtime) = open();
    let chat_id = create_api_resident(&mut runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    start_listener(&runtime);

    // Completion drops the pending queue and disables every source in the same
    // store transaction, so the enabled-source rule alone stops the listener.
    runtime
        .lock()
        .expect("runtime lock")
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
    tick(&runtime);
    assert_eq!(bound_address(&runtime), None);
    tick(&runtime);
    assert_eq!(
        bound_address(&runtime),
        None,
        "a completed Resident never rebinds"
    );
}

/// Ticks until a listener is bound, and returns its address.
fn start_listener_again(runtime: &Arc<Mutex<DesktopRuntime>>) -> Option<SocketAddr> {
    tick(runtime);
    bound_address(runtime)
}

#[test]
fn a_port_conflict_pauses_every_api_resident_and_is_not_retried_in_a_loop() {
    let (_root, mut runtime) = open();
    let first = create_resident(
        &mut runtime,
        "cmd.resident.api.conflict.a",
        json!([{ "kind": "api", "config": {} }]),
    );
    let second = create_resident(
        &mut runtime,
        "cmd.resident.api.conflict.b",
        json!([{ "kind": "api", "config": {} }]),
    );

    // Hold the port the registry is asked to bind.
    let occupied = TcpListener::bind("127.0.0.1:0").expect("occupy a port");
    let port = occupied.local_addr().expect("address").port();
    let runtime = Arc::new(Mutex::new(runtime));
    {
        let core = runtime.lock().expect("runtime lock");
        core.http.listen_on(port);
    }

    tick(&runtime);
    {
        let core = runtime.lock().expect("runtime lock");
        for chat_id in [&first, &second] {
            let record = core
                .residents
                .load_resident(chat_id, RESIDENT_BRANCH_ID)
                .expect("resident row")
                .expect("resident row");
            assert_eq!(record.state, ResidentState::Paused, "{chat_id}");
            assert_eq!(record.pause_reason, Some(PauseReason::Dependency));
            let detail = record.pause_detail.clone().expect("a detail");
            assert!(detail.contains(&port.to_string()), "{detail}");
            assert!(detail.contains("127.0.0.1"), "{detail}");
        }
        let identity = StableId::parse(first.clone()).expect("Chat ID");
        let events = core.history.events_for_chat(&identity).expect("events");
        assert!(events.iter().any(|event| {
            event.kind == "chat.resident-state-changed"
                && event.payload["cause"] == "api_bind_failed"
                && event.payload["reason"] == "dependency"
        }));
    }

    // The failed bind is latched: later ticks do not fight for the occupied
    // port, and no pause reason is rewritten.
    let attempts = |runtime: &Arc<Mutex<DesktopRuntime>>| {
        runtime.lock().expect("runtime lock").http.bind_attempts()
    };
    assert_eq!(attempts(&runtime), 1, "one attempt per user action");
    tick(&runtime);
    tick(&runtime);
    tick(&runtime);
    assert_eq!(attempts(&runtime), 1, "the latch suppresses every retry");
    assert_eq!(bound_address(&runtime), None);

    // Releasing the port and resuming binds it, once.
    drop(occupied);
    runtime
        .lock()
        .expect("runtime lock")
        .command(command(
            "cmd.resident.api.resume",
            "resident_resume",
            Some(&first),
            json!({}),
        ))
        .expect("resume");
    tick(&runtime);
    assert_eq!(
        bound_address(&runtime).map(|address| address.port()),
        Some(port)
    );
    assert_eq!(attempts(&runtime), 2, "the resume cleared the latch once");

    // Once bound, later ticks neither rebind nor retry.
    tick(&runtime);
    assert_eq!(attempts(&runtime), 2);
    assert_eq!(
        bound_address(&runtime).map(|address| address.port()),
        Some(port)
    );
}

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

/// A local callback target that accepts one request and reports the raw bytes.
fn callback_target() -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("callback listener");
    let address = listener.local_addr().expect("address");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut raw = Vec::new();
            let mut buffer = [0u8; 4096];
            // Read the head, then exactly the declared body.
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        raw.extend_from_slice(&buffer[..read]);
                        if let Some((head, body)) = split_raw(&raw) {
                            let declared = head
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("Content-Length:")
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if body.len() >= declared {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            let _ = sender.send(String::from_utf8_lossy(&raw).into_owned());
        }
    });
    (address, receiver)
}

fn split_raw(raw: &[u8]) -> Option<(String, &[u8])> {
    let position = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..position]).into_owned();
    Some((head, &raw[position + 4..]))
}

#[test]
fn a_settled_prompt_reports_to_its_callback_once() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = create_api_resident(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "callback answer")));
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);
    let (callback_address, posted) = callback_target();

    let accepted = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({
            "prompt": "Report the weather.",
            "callbackUrl": format!("http://{callback_address}/done"),
        })
        .to_string(),
    );
    assert_eq!(accepted.status, 202);
    let prompt_id = accepted.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();

    tick(&runtime);
    wait_until(&runtime, |core| {
        core.residents
            .get_prompt(&chat_id, &prompt_id)
            .ok()
            .flatten()
            .is_some_and(|item| item.status == QueueStatus::Completed)
    });
    tick(&runtime);

    let raw = posted
        .recv_timeout(Duration::from_secs(15))
        .expect("the callback was delivered");
    let (head, body) = split_raw(raw.as_bytes()).expect("a complete request");
    assert!(head.starts_with("POST /done HTTP/1.1"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{head}"
    );
    let payload: Value = serde_json::from_slice(body).expect("a JSON callback body");
    assert_eq!(payload["promptId"], prompt_id);
    assert_eq!(payload["residentId"], chat_id);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["result"], "callback answer");
    assert!(payload["error"].is_null());
    assert!(payload["startedAt"].as_i64().is_some());
    assert!(payload["finishedAt"].as_i64().is_some());

    // Later ticks never repeat the report, and the prompt keeps its result.
    tick(&runtime);
    tick(&runtime);
    assert!(
        posted.recv_timeout(Duration::from_millis(400)).is_err(),
        "a settled prompt reports once"
    );
    let finished = get(
        address,
        &format!("/v1/residents/{chat_id}/prompts/{prompt_id}"),
    );
    assert_eq!(finished.body["status"], "completed");
    assert_eq!(finished.body["result"], "callback answer");
}

#[test]
fn a_callback_that_cannot_be_delivered_leaves_the_prompt_completed() {
    let (_root, mut runtime) = open();
    configure(&mut runtime);
    let chat_id = create_api_resident(&mut runtime);
    runtime.install_test_pipeline(|request| Ok(fixture_result(&request, "unaffected answer")));
    let runtime = Arc::new(Mutex::new(runtime));
    let address = start_listener(&runtime);

    // Port 1 on loopback refuses immediately, so the delivery attempt fails
    // without waiting for a timeout.
    let accepted = post_json(
        address,
        &format!("/v1/residents/{chat_id}/prompts"),
        &json!({
            "prompt": "Do the work.",
            "callbackUrl": "http://127.0.0.1:1/unreachable",
        })
        .to_string(),
    );
    let prompt_id = accepted.body["promptId"]
        .as_str()
        .expect("a prompt id")
        .to_owned();

    tick(&runtime);
    wait_until(&runtime, |core| {
        core.residents
            .get_prompt(&chat_id, &prompt_id)
            .ok()
            .flatten()
            .is_some_and(|item| item.status == QueueStatus::Completed)
    });
    tick(&runtime);
    thread::sleep(Duration::from_millis(300));

    let status = get(
        address,
        &format!("/v1/residents/{chat_id}/prompts/{prompt_id}"),
    );
    assert_eq!(status.status, 200);
    assert_eq!(status.body["status"], "completed");
    assert_eq!(status.body["result"], "unaffected answer");
    let core = runtime.lock().expect("runtime lock");
    let record = core
        .residents
        .load_resident(&chat_id, RESIDENT_BRANCH_ID)
        .expect("resident row")
        .expect("resident row");
    assert_eq!(record.state, ResidentState::Idle, "a callback never pauses");
}

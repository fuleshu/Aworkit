use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

use aworkit_capability_host::{
    CancellationToken, InjectionTargetV1, MCP_PROTOCOL_2025_11_25, MCP_PROTOCOL_2026_07_28,
    McpCallKindV1, McpCallV1, McpInputKindV1, McpPeerTransportConfigV1, McpServerManifestV1,
    McpSessionManager, McpStdioTransportConfigV1, McpStreamableHttpTransportConfigV1,
    McpTransportEndpointV1, McpTransportKindV1, OutcomeDispositionV1, ProductionMcpPeer,
    RedeemLeaseRequestV1, RetrySafetyV1, SecretDeliveryV1, SecretFieldPlanV1, SecretLeaseClientV1,
    SecretLeaseHandleV1, SecretMaterializationError, SecretMaterializationPlanV1,
    SecretMaterializer,
};
use aworkit_protocol::{ProcessGeneration, StableId};
use zeroize::Zeroizing;

const BINDING_HASH: &str =
    "sha256:5555555555555555555555555555555555555555555555555555555555555555";
const HTTP_SECRET: &str = "mcp-fixture-token";

fn stable_id(value: &str) -> StableId {
    StableId::parse(value).expect("test stable ID")
}

fn python_executable() -> PathBuf {
    ["/usr/bin/python3", "/usr/local/bin/python3"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .or_else(|| {
            Command::new("python")
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|path| PathBuf::from(path.trim()))
                .filter(|path| path.is_file())
        })
        .expect("a system Python 3 interpreter for the hermetic MCP fixture")
}

fn fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio_fixture.py")
}

fn manifest(
    server_id: &str,
    transport: McpTransportKindV1,
    minimum_protocol_version: u16,
) -> McpServerManifestV1 {
    McpServerManifestV1 {
        server_id: stable_id(server_id),
        adapter_version: "rmcp-3.1.4".into(),
        binding_hash: BINDING_HASH.into(),
        host_generation: ProcessGeneration(17),
        configured: true,
        enabled: true,
        core_attested: true,
        transport,
        minimum_protocol_version,
        maximum_protocol_version: MCP_PROTOCOL_2026_07_28,
        maximum_in_flight: 2,
        maximum_progress_events: 4,
        secret_slots: Vec::new(),
        workspace_roots: Vec::new(),
    }
}

#[test]
fn real_stdio_peer_negotiates_legacy_discovers_and_calls_a_tool() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("held");
    let config = McpPeerTransportConfigV1 {
        server_id: stable_id("mcp.fixture"),
        binding_hash: BINDING_HASH.into(),
        endpoint: McpTransportEndpointV1::Stdio(McpStdioTransportConfigV1 {
            executable: python_executable(),
            arguments: vec![
                fixture_script().display().to_string(),
                "--hold-marker".into(),
                marker.display().to_string(),
            ],
            working_directory: None,
            public_environment: BTreeMap::new(),
        }),
    };
    let peer = Arc::new(ProductionMcpPeer::new(vec![config]).expect("production MCP peer"));
    let manager = Arc::new(McpSessionManager::new(ProcessGeneration(17), peer));

    let snapshot = manager
        .open(manifest(
            "mcp.fixture",
            McpTransportKindV1::Stdio,
            MCP_PROTOCOL_2025_11_25,
        ))
        .expect("real STDIO initialization");
    assert_eq!(snapshot.protocol_version, MCP_PROTOCOL_2025_11_25);
    assert!(snapshot.features.tools);
    assert_eq!(snapshot.catalog.tools.len(), 1);
    assert_eq!(snapshot.catalog.tools[0].name, "echo");
    let hints = snapshot.catalog.tools[0]
        .annotations
        .as_ref()
        .expect("server annotations");
    assert_eq!(hints.read_only_hint, Some(true));
    assert_eq!(hints.destructive_hint, Some(false));
    assert!(
        !snapshot.catalog.tools[0].side_effect_known_read_only,
        "approval hints never prove side-effect freedom"
    );

    let outcome = manager
        .invoke(
            &stable_id("mcp.fixture"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.fixture-echo"),
                kind: McpCallKindV1::Tool,
                name: "echo".into(),
                expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
                arguments: serde_json::json!({"message": "hello from Aworkit"}),
                resume: None,
            },
        )
        .expect("real STDIO tool call");

    assert_eq!(
        outcome
            .result
            .as_ref()
            .and_then(|result| result.get("structuredContent"))
            .and_then(|value| value.get("echo"))
            .and_then(serde_json::Value::as_str),
        Some("hello from Aworkit")
    );
    assert_eq!(outcome.progress.len(), 1);
    assert_eq!(outcome.progress[0].message, "echoed");

    // A server that ignores cancellation must release the local wait without
    // making it safe to assume the tool had no effects or to replay it.
    let cancellation = CancellationToken::default();
    let tool = McpCallV1 {
        invocation_id: stable_id("invocation.fixture-hold"),
        kind: McpCallKindV1::Tool,
        name: "echo".into(),
        expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
        arguments: serde_json::json!({"message": "__hold__"}),
        resume: None,
    };
    let (finished, result) = std::sync::mpsc::channel();
    let worker = {
        let manager = manager.clone();
        let token = cancellation.clone();
        thread::spawn(move || {
            finished
                .send(manager.invoke_cancellable(&stable_id("mcp.fixture"), &tool, &token))
                .unwrap();
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !marker.is_file() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        marker.is_file(),
        "the MCP server received the hanging request"
    );
    cancellation.cancel();
    let outcome = result
        .recv_timeout(Duration::from_secs(2))
        .expect("Stop releases the local wait")
        .unwrap();
    assert_eq!(
        outcome.outcome.disposition,
        OutcomeDispositionV1::OutcomeUncertain
    );
    assert_eq!(outcome.outcome.retry_safety, RetrySafetyV1::NotSafe);
    worker.join().unwrap();
    manager.close(&stable_id("mcp.fixture")).expect("close");
}

#[test]
fn real_streamable_http_peer_discovers_and_calls_a_stateless_modern_server() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let server = thread::spawn(move || {
        let mut methods = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("fixture request");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("fixture timeout");
            let (request, headers) = read_http_json(&mut stream);
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer mcp-fixture-token")
            );
            let method = request["method"]
                .as_str()
                .expect("JSON-RPC method")
                .to_owned();
            let id = request["id"].clone();
            let result = match method.as_str() {
                "server/discover" => serde_json::json!({
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                    "ttlMs": 0,
                    "cacheScope": "private"
                }),
                "tools/list" => serde_json::json!({
                    "resultType": "complete",
                    "tools": [{
                        "name": "echo",
                        "description": "Echo one message",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"message": {"type": "string"}},
                            "required": ["message"]
                        }
                    }],
                    "ttlMs": 0,
                    "cacheScope": "private"
                }),
                "tools/call" => serde_json::json!({
                    "resultType": "complete",
                    "content": [{"type": "text", "text": "HTTP echo complete"}],
                    "structuredContent": {
                        "echo": request["params"]["arguments"]["message"].clone(),
                        "secretEcho": HTTP_SECRET
                    },
                    "isError": false
                }),
                other => panic!("unexpected fixture method: {other}"),
            };
            methods.push(method);
            write_http_json(
                &mut stream,
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        }
        methods
    });

    let config = McpPeerTransportConfigV1 {
        server_id: stable_id("mcp.http-fixture"),
        binding_hash: BINDING_HASH.into(),
        endpoint: McpTransportEndpointV1::StreamableHttp(McpStreamableHttpTransportConfigV1 {
            endpoint: format!("http://{address}/mcp"),
            allow_stateless: true,
            maximum_sse_event_bytes: 1024 * 1024,
            bearer_token_secret_slot: Some("token".into()),
        }),
    };
    let peer = Arc::new(ProductionMcpPeer::new(vec![config]).expect("production MCP peer"));
    let materialization = SecretMaterializer::new(FixtureLeaseClient)
        .materialize(&SecretMaterializationPlanV1 {
            decision_id: stable_id("decision.http-fixture"),
            invocation_id: stable_id("invocation.http-connect"),
            host_generation: ProcessGeneration(17),
            lease: SecretLeaseHandleV1 {
                lease_id: stable_id("lease.http-fixture"),
            },
            fields: vec![SecretFieldPlanV1 {
                field: "token".into(),
                target: InjectionTargetV1::Header("Authorization".into()),
            }],
        })
        .expect("materialized HTTP credential");
    peer.stage_materialized_secrets(&stable_id("mcp.http-fixture"), materialization)
        .expect("stage HTTP credential");
    let manager = McpSessionManager::new(ProcessGeneration(17), peer);

    let mut http_manifest = manifest(
        "mcp.http-fixture",
        McpTransportKindV1::StreamableHttp,
        MCP_PROTOCOL_2026_07_28,
    );
    http_manifest.secret_slots = vec!["token".into()];
    let snapshot = manager.open(http_manifest).expect("modern HTTP discovery");
    assert_eq!(snapshot.protocol_version, MCP_PROTOCOL_2026_07_28);
    assert_eq!(snapshot.catalog.tools.len(), 1);

    let outcome = manager
        .invoke(
            &stable_id("mcp.http-fixture"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.http-echo"),
                kind: McpCallKindV1::Tool,
                name: "echo".into(),
                expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
                arguments: serde_json::json!({"message": "hello over HTTP"}),
                resume: None,
            },
        )
        .expect("modern HTTP tool call");
    assert_eq!(
        outcome
            .result
            .as_ref()
            .and_then(|result| result.get("structuredContent"))
            .and_then(|value| value.get("echo"))
            .and_then(serde_json::Value::as_str),
        Some("hello over HTTP")
    );
    assert_eq!(
        outcome
            .result
            .as_ref()
            .and_then(|result| result.get("structuredContent"))
            .and_then(|value| value.get("secretEcho"))
            .and_then(serde_json::Value::as_str),
        Some("[REDACTED]")
    );
    manager
        .close(&stable_id("mcp.http-fixture"))
        .expect("close");
    assert_eq!(
        server.join().expect("fixture server"),
        ["server/discover", "tools/list", "tools/call"]
    );
}

/// Discovers a modern server over stateless HTTP with one bearer credential
/// staged, so an MRTR test can focus on the round trip itself.
fn staged_http_peer(server_id: &str, address: std::net::SocketAddr) -> Arc<ProductionMcpPeer> {
    let config = McpPeerTransportConfigV1 {
        server_id: stable_id(server_id),
        binding_hash: BINDING_HASH.into(),
        endpoint: McpTransportEndpointV1::StreamableHttp(McpStreamableHttpTransportConfigV1 {
            endpoint: format!("http://{address}/mcp"),
            allow_stateless: true,
            maximum_sse_event_bytes: 1024 * 1024,
            bearer_token_secret_slot: Some("token".into()),
        }),
    };
    let peer = Arc::new(ProductionMcpPeer::new(vec![config]).expect("production MCP peer"));
    let materialization = SecretMaterializer::new(FixtureLeaseClient)
        .materialize(&SecretMaterializationPlanV1 {
            decision_id: stable_id("decision.http-fixture"),
            invocation_id: stable_id("invocation.http-connect"),
            host_generation: ProcessGeneration(17),
            lease: SecretLeaseHandleV1 {
                lease_id: stable_id("lease.http-fixture"),
            },
            fields: vec![SecretFieldPlanV1 {
                field: "token".into(),
                target: InjectionTargetV1::Header("Authorization".into()),
            }],
        })
        .expect("materialized HTTP credential");
    peer.stage_materialized_secrets(&stable_id(server_id), materialization)
        .expect("stage HTTP credential");
    peer
}

fn modern_discover_result() -> serde_json::Value {
    serde_json::json!({
        "resultType": "complete",
        "supportedVersions": ["2026-07-28"],
        "capabilities": {"tools": {}},
        "ttlMs": 0,
        "cacheScope": "private"
    })
}

fn modern_tools_list(tool: &str) -> serde_json::Value {
    serde_json::json!({
        "resultType": "complete",
        "tools": [{
            "name": tool,
            "description": "Fixture tool",
            "inputSchema": {"type": "object", "properties": {}}
        }],
        "ttlMs": 0,
        "cacheScope": "private"
    })
}

/// SEP-2322: a stateless server answers `tools/call` with `input_required` and
/// an opaque `requestState`; the client fulfils `roots/list` from the attested
/// workspace roots and retries the *same* call with the responses echoed back.
#[test]
fn mrtr_roots_round_trip_resumes_the_same_tool_call() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let server = thread::spawn(move || {
        let mut rounds = Vec::new();
        for index in 0..4 {
            let (mut stream, _) = listener.accept().expect("fixture request");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("fixture timeout");
            let (request, _headers) = read_http_json(&mut stream);
            let method = request["method"]
                .as_str()
                .expect("JSON-RPC method")
                .to_owned();
            let id = request["id"].clone();
            let result = match (index, method.as_str()) {
                (0, "server/discover") => modern_discover_result(),
                (1, "tools/list") => modern_tools_list("needs_roots"),
                (2, "tools/call") => {
                    assert!(
                        request["params"].get("inputResponses").is_none(),
                        "the first round carries no responses"
                    );
                    rounds.push(request["params"].clone());
                    serde_json::json!({
                        "resultType": "input_required",
                        "inputRequests": {"workspace": {"method": "roots/list"}},
                        "requestState": "opaque-state-1"
                    })
                }
                (3, "tools/call") => {
                    assert_eq!(
                        request["params"]["requestState"],
                        serde_json::json!("opaque-state-1"),
                        "the opaque request state is echoed verbatim"
                    );
                    assert_eq!(
                        request["params"]["inputResponses"]["workspace"]["roots"][0]["uri"],
                        serde_json::json!("file:///home/agent/project"),
                        "the attested workspace root becomes a file URI"
                    );
                    rounds.push(request["params"].clone());
                    serde_json::json!({
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "round trip complete"}],
                        "structuredContent": {"rounds": 2},
                        "isError": false
                    })
                }
                (index, method) => panic!("unexpected fixture request {index}: {method}"),
            };
            write_http_json(
                &mut stream,
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        }
        rounds
    });

    let peer = staged_http_peer("mcp.mrtr-roots", address);
    let manager = McpSessionManager::new(ProcessGeneration(17), peer);
    let mut http_manifest = manifest(
        "mcp.mrtr-roots",
        McpTransportKindV1::StreamableHttp,
        MCP_PROTOCOL_2026_07_28,
    );
    http_manifest.secret_slots = vec!["token".into()];
    http_manifest.workspace_roots = vec!["/home/agent/project".into()];
    let snapshot = manager.open(http_manifest).expect("modern discovery");

    let outcome = manager
        .invoke(
            &stable_id("mcp.mrtr-roots"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.mrtr-roots"),
                kind: McpCallKindV1::Tool,
                name: "needs_roots".into(),
                expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
                arguments: serde_json::json!({}),
                resume: None,
            },
        )
        .expect("MRTR tool call settles");
    assert!(
        outcome.pending_input.is_none(),
        "a fulfilled round trip leaves nothing pending"
    );
    assert_eq!(
        outcome
            .result
            .as_ref()
            .and_then(|result| result.get("structuredContent"))
            .and_then(|value| value.get("rounds"))
            .and_then(serde_json::Value::as_u64),
        Some(2)
    );
    manager.close(&stable_id("mcp.mrtr-roots")).expect("close");
    let rounds = server.join().expect("fixture server");
    assert_eq!(rounds.len(), 2, "exactly one retry round");
    assert!(
        rounds[1].get("inputResponses").is_some(),
        "the retry carries the fulfilled responses"
    );
}

/// SEP-2322: elicitation needs an interactive decision this host has no surface
/// for. The exchange must end with a typed pending input, not a generic failure.
#[test]
fn mrtr_elicitation_is_reported_as_pending_input() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let server = thread::spawn(move || {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().expect("fixture request");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("fixture timeout");
            let (request, _headers) = read_http_json(&mut stream);
            let method = request["method"]
                .as_str()
                .expect("JSON-RPC method")
                .to_owned();
            let id = request["id"].clone();
            let result = match (index, method.as_str()) {
                (0, "server/discover") => modern_discover_result(),
                (1, "tools/list") => modern_tools_list("needs_choice"),
                (2, "tools/call") => serde_json::json!({
                    "resultType": "input_required",
                    "inputRequests": {"confirm": {
                        "method": "elicitation/create",
                        "params": {
                            "message": "Pick a target workspace before publishing",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "workspace": {
                                        "type": "string",
                                        "title": "Workspace",
                                        "enum": ["stable", "beta"]
                                    }
                                },
                                "required": ["workspace"]
                            }
                        }
                    }},
                    "requestState": "opaque-state-2"
                }),
                (index, method) => panic!("unexpected fixture request {index}: {method}"),
            };
            write_http_json(
                &mut stream,
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        }
    });

    let peer = staged_http_peer("mcp.mrtr-elicitation", address);
    let manager = McpSessionManager::new(ProcessGeneration(17), peer);
    let mut http_manifest = manifest(
        "mcp.mrtr-elicitation",
        McpTransportKindV1::StreamableHttp,
        MCP_PROTOCOL_2026_07_28,
    );
    http_manifest.secret_slots = vec!["token".into()];
    let snapshot = manager.open(http_manifest).expect("modern discovery");

    let outcome = manager
        .invoke(
            &stable_id("mcp.mrtr-elicitation"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.mrtr-elicitation"),
                kind: McpCallKindV1::Tool,
                name: "needs_choice".into(),
                expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
                arguments: serde_json::json!({}),
                resume: None,
            },
        )
        .expect("settled outcome");
    assert!(outcome.result.is_none(), "no server result was produced");
    let pending = outcome
        .pending_input
        .expect("the server's own request is surfaced");
    assert_eq!(pending.requests.len(), 1);
    assert_eq!(pending.requests[0].kind, McpInputKindV1::Elicitation);
    assert_eq!(
        pending.requests[0].field.as_deref(),
        Some("workspace"),
        "the projected request names the schema field the answer fills"
    );
    assert_eq!(
        pending.requests[0].choices,
        vec![
            aworkit_capability_host::McpInputOptionV1 {
                value: "stable".into(),
                label: "stable".into(),
            },
            aworkit_capability_host::McpInputOptionV1 {
                value: "beta".into(),
                label: "beta".into(),
            },
        ],
        "a single enum property becomes labelled choices"
    );
    assert_eq!(
        pending.request_state.as_deref(),
        Some("opaque-state-2"),
        "the continuation handle travels with the request so an answer can finish the call"
    );
    assert!(
        pending.message.contains("Pick a target workspace"),
        "the server's prompt reaches the caller: {}",
        pending.message
    );
    assert!(
        pending.message.starts_with("MCP server requires input"),
        "the message explains why the call did not complete: {}",
        pending.message
    );
    manager
        .close(&stable_id("mcp.mrtr-elicitation"))
        .expect("close");
    server.join().expect("fixture server");
}

/// SEP-2322 continuation: the suspended call is settled as awaiting input, and
/// an explicit resume carrying the user's answer finishes the *same* server call
/// with the peer's own `requestState`.
#[test]
fn mrtr_elicitation_continuation_completes_the_call() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let server = thread::spawn(move || {
        for index in 0..4 {
            let (mut stream, _) = listener.accept().expect("fixture request");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("fixture timeout");
            let (request, _headers) = read_http_json(&mut stream);
            let method = request["method"]
                .as_str()
                .expect("JSON-RPC method")
                .to_owned();
            let id = request["id"].clone();
            let result = match (index, method.as_str()) {
                (0, "server/discover") => modern_discover_result(),
                (1, "tools/list") => modern_tools_list("needs_choice"),
                (2, "tools/call") => {
                    assert!(
                        request["params"].get("inputResponses").is_none(),
                        "the first dispatch answers nothing"
                    );
                    serde_json::json!({
                        "resultType": "input_required",
                        "inputRequests": {"confirm": {
                            "method": "elicitation/create",
                            "params": {
                                "message": "Pick a release channel",
                                "requestedSchema": {
                                    "type": "object",
                                    "properties": {
                                        "channel": {
                                            "type": "string",
                                            "enum": ["stable", "beta"]
                                        }
                                    },
                                    "required": ["channel"]
                                }
                            }
                        }},
                        "requestState": "opaque-state-3"
                    })
                }
                (3, "tools/call") => {
                    assert_eq!(
                        request["params"]["requestState"],
                        serde_json::json!("opaque-state-3"),
                        "the continuation echoes the peer's own state"
                    );
                    assert_eq!(
                        request["params"]["inputResponses"]["confirm"],
                        serde_json::json!({"action": "accept", "content": {"channel": "beta"}}),
                        "the user's answer travels back under the server's key"
                    );
                    serde_json::json!({
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "channel set"}],
                        "structuredContent": {"channel": "beta"},
                        "isError": false
                    })
                }
                (index, method) => panic!("unexpected fixture request {index}: {method}"),
            };
            write_http_json(
                &mut stream,
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        }
    });

    let peer = staged_http_peer("mcp.mrtr-continuation", address);
    let manager = McpSessionManager::new(ProcessGeneration(17), peer);
    let mut http_manifest = manifest(
        "mcp.mrtr-continuation",
        McpTransportKindV1::StreamableHttp,
        MCP_PROTOCOL_2026_07_28,
    );
    http_manifest.secret_slots = vec!["token".into()];
    let snapshot = manager.open(http_manifest).expect("modern discovery");
    let schema_hash = snapshot.catalog.tools[0].input_schema_hash.clone();

    let suspended = manager
        .invoke(
            &stable_id("mcp.mrtr-continuation"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.mrtr-suspend"),
                kind: McpCallKindV1::Tool,
                name: "needs_choice".into(),
                expected_schema_hash: Some(schema_hash.clone()),
                arguments: serde_json::json!({}),
                resume: None,
            },
        )
        .expect("settled suspension");
    assert_eq!(
        suspended.outcome.disposition,
        OutcomeDispositionV1::AwaitingClientInput,
        "a server waiting for the user is neither a success nor a failure"
    );
    assert!(
        suspended.result.is_none(),
        "no server result exists yet, so none is invented"
    );
    let pending = suspended.pending_input.expect("the question is carried");
    assert_eq!(pending.requests[0].field.as_deref(), Some("channel"));

    let completed = manager
        .invoke(
            &stable_id("mcp.mrtr-continuation"),
            &McpCallV1 {
                invocation_id: stable_id("invocation.mrtr-continue"),
                kind: McpCallKindV1::Tool,
                name: "needs_choice".into(),
                expected_schema_hash: Some(schema_hash),
                arguments: serde_json::json!({}),
                resume: Some(aworkit_capability_host::McpInputResumeV1 {
                    responses: BTreeMap::from([(
                        "confirm".into(),
                        serde_json::json!({"action": "accept", "content": {"channel": "beta"}}),
                    )]),
                    request_state: pending.request_state.clone(),
                }),
            },
        )
        .expect("continuation settles");
    assert_eq!(
        completed.outcome.disposition,
        OutcomeDispositionV1::Succeeded
    );
    assert_eq!(
        completed
            .result
            .as_ref()
            .and_then(|result| result.get("structuredContent"))
            .and_then(|value| value.get("channel"))
            .and_then(serde_json::Value::as_str),
        Some("beta")
    );
    manager
        .close(&stable_id("mcp.mrtr-continuation"))
        .expect("close");
    server.join().expect("fixture server");
}

fn read_http_json(stream: &mut TcpStream) -> (serde_json::Value, BTreeMap<String, String>) {
    let mut received = Vec::new();
    let header_end = loop {
        let mut buffer = [0_u8; 4096];
        let count = stream.read(&mut buffer).expect("read fixture request");
        assert!(count > 0, "HTTP request ended before its headers");
        received.extend_from_slice(&buffer[..count]);
        if let Some(index) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        assert!(received.len() <= 64 * 1024, "fixture headers are bounded");
    };
    let headers = std::str::from_utf8(&received[..header_end]).expect("ASCII fixture headers");
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .expect("content-length header");
    let headers = headers
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    while received.len() < header_end + content_length {
        let mut buffer = [0_u8; 4096];
        let count = stream.read(&mut buffer).expect("read fixture body");
        assert!(count > 0, "HTTP request ended before its body");
        received.extend_from_slice(&buffer[..count]);
    }
    let body = serde_json::from_slice(&received[header_end..header_end + content_length])
        .expect("JSON fixture request");
    (body, headers)
}

fn write_http_json(stream: &mut TcpStream, body: &serde_json::Value) {
    let body = serde_json::to_vec(body).expect("JSON fixture response");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .expect("write fixture headers");
    stream.write_all(&body).expect("write fixture body");
    stream.flush().expect("flush fixture response");
}

#[derive(Clone, Copy)]
struct FixtureLeaseClient;

impl SecretLeaseClientV1 for FixtureLeaseClient {
    fn redeem(
        &self,
        _request: &RedeemLeaseRequestV1,
    ) -> Result<SecretDeliveryV1, SecretMaterializationError> {
        Ok(SecretDeliveryV1 {
            fields: BTreeMap::from([(
                "token".into(),
                Zeroizing::new(HTTP_SECRET.as_bytes().to_vec()),
            )]),
        })
    }

    fn revoke(&self, _lease_id: &StableId) -> Result<(), SecretMaterializationError> {
        Ok(())
    }
}

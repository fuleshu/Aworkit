//! Frozen per-Run MCP tool runtime used by the desktop Agent tool loop.
//!
//! Each production Run owns a transport set from its frozen Settings. New Chats
//! can use updated plugins while existing Chats retain their exact connections
//! and discovery snapshots. Tests may install a single scripted peer.

use std::{collections::BTreeMap, sync::Mutex};

use aworkit_capability_host::{
    CancellationToken, McpCallOutcomeV1, McpCallV1, McpCancellationReceiptV1,
    McpCapabilitySnapshotV1, McpPeerPort, McpServerManifestV1, McpSessionError, McpSessionManager,
    McpTransportEndpointV1, ProductionMcpPeer, SecretMaterializationV1,
};
use aworkit_protocol::{ProcessGeneration, StableId};
use std::sync::Arc;

mod names;
mod result;
pub(crate) use names::{mcp_fallback_label, mcp_provider_name, portable_frozen_name};
pub(crate) use result::model_result;

/// The capability-id prefix for MCP tools: `mcp://<server>/<tool>`.
pub(crate) const MCP_CAPABILITY_PREFIX: &str = "mcp://";
pub(crate) const MCP_ADAPTER_ID: &str = "adapter.mcp.v1";
pub(crate) const MCP_ADAPTER_VERSION: &str = "1.0.0";
pub(crate) const MCP_SCOPE: &str = "mcp.invoke";
/// Split an `mcp://<server>/<tool>` capability id into its two exact parts.
pub(crate) fn split_mcp_capability(capability_id: &str) -> Result<(&str, &str), String> {
    let remainder = capability_id
        .strip_prefix(MCP_CAPABILITY_PREFIX)
        .ok_or_else(|| format!("capability '{capability_id}' has no mcp:// prefix"))?;
    let (server, tool) = remainder
        .split_once('/')
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty() && !tool.contains('/'))
        .ok_or_else(|| {
            format!("capability '{capability_id}' must name exactly mcp://<server>/<tool>")
        })?;
    Ok((server, tool))
}

/// One frozen-Run server preparation handed from the owning service to the
/// pipeline: the core-attested manifest, the exact transport endpoint used to
/// build the production peer, and the already-materialized credential slots.
/// No secret values leave this struct.
pub(crate) struct McpRunServerPreparationV1 {
    pub manifest: McpServerManifestV1,
    pub endpoint: McpTransportEndpointV1,
    pub materialization: Option<SecretMaterializationV1>,
}

#[derive(Default)]
struct McpToolRuntimeStateV1 {
    peer: Option<Arc<dyn McpPeerPort>>,
    manager: Option<Arc<McpSessionManager>>,
    production_runs: BTreeMap<String, Arc<McpSessionManager>>,
    /// Run-frozen discovery snapshots: run id -> server id -> snapshot.
    frozen: BTreeMap<String, BTreeMap<String, McpCapabilitySnapshotV1>>,
    /// Dispatch-scoped cancellation tokens keyed by the broker's scoped token
    /// id. One entry per admitted MCP dispatch; removed once settled.
    dispatch_tokens: BTreeMap<String, CancellationToken>,
}

/// Why one MCP call could not be dispatched.
///
/// The distinction is the whole point of the type: a server that is not running
/// (or that stopped responding) is a condition a human — or the model — fixes by
/// starting it, so the model-facing result says exactly that. Anything else is a
/// refused call whose own error is the useful information. Both keep the tool in
/// the Chat's offered set, so neither is a revoked capability.
#[derive(Debug)]
pub(crate) enum McpDispatchErrorV1 {
    /// No session could be opened, or the open one lost its transport and could
    /// not be reconnected: the server is not reachable right now.
    Unreachable(String),
    /// The session is open and refused this call; the error names why.
    Rejected(String),
}

impl McpDispatchErrorV1 {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unreachable(error) | Self::Rejected(error) => error,
        }
    }

    pub(crate) fn is_unreachable(&self) -> bool {
        matches!(self, Self::Unreachable(_))
    }
}

/// Per-Run production sessions and frozen catalog state, plus a scripted test port.
pub(crate) struct McpToolRuntimeV1 {
    generation: ProcessGeneration,
    state: Mutex<McpToolRuntimeStateV1>,
}

impl McpToolRuntimeV1 {
    /// Creates an uninstalled runtime. Sessions cannot open until a peer is
    /// installed by the owning service (production) or a test.
    #[must_use]
    pub(crate) fn new(generation: ProcessGeneration) -> Self {
        Self {
            generation,
            state: Mutex::new(McpToolRuntimeStateV1::default()),
        }
    }

    /// Installs a scripted/test peer with no secret staging.
    pub(crate) fn install_scripted_peer(&self, peer: Arc<dyn McpPeerPort>) -> Result<(), String> {
        self.install(peer)
    }

    /// Whether no transport peer has been installed for this generation yet.
    #[cfg(test)]
    pub(crate) fn needs_install(&self) -> Result<bool, String> {
        Ok(self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?
            .peer
            .is_none())
    }

    fn install(&self, peer: Arc<dyn McpPeerPort>) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
        if state.peer.is_some() {
            return Err(
                "an MCP transport peer is already installed for this application generation".into(),
            );
        }
        let manager = Arc::new(McpSessionManager::new(self.generation, peer.clone()));
        state.peer = Some(peer);
        state.manager = Some(manager);
        Ok(())
    }

    /// A new Chat gets its own transport set, so edited Settings cannot replace
    /// sessions belonging to another frozen Chat. Scripted peers remain test-only.
    pub(crate) fn prepare_production_run(
        &self,
        run_id: &StableId,
        servers: &mut [McpRunServerPreparationV1],
    ) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned")?;
        if state.peer.is_some() || state.production_runs.contains_key(run_id.as_str()) {
            return Ok(());
        }
        let configs = servers
            .iter()
            .map(|server| aworkit_capability_host::McpPeerTransportConfigV1 {
                server_id: server.manifest.server_id.clone(),
                binding_hash: server.manifest.binding_hash.clone(),
                endpoint: server.endpoint.clone(),
            })
            .collect();
        let peer = Arc::new(
            ProductionMcpPeer::with_limits(configs, super::mcp::production_peer_limits())
                .map_err(|e| e.to_string())?,
        );
        for server in servers {
            if let Some(materialization) = server.materialization.take() {
                peer.stage_materialized_secrets(&server.manifest.server_id, materialization)
                    .map_err(|e| e.to_string())?;
            }
        }
        state.production_runs.insert(
            run_id.to_string(),
            Arc::new(McpSessionManager::new(self.generation, peer)),
        );
        Ok(())
    }

    /// Opens or reuses the exact attested session for a frozen Run and records
    /// the discovery snapshot in that Run's freeze map. A changed manifest
    /// fails closed with binding drift.
    pub(crate) fn open_frozen(
        &self,
        run_id: &StableId,
        manifest: &McpServerManifestV1,
        cancellation: &CancellationToken,
    ) -> Result<McpCapabilitySnapshotV1, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
        let run_key = run_id.as_str().to_owned();
        let server_key = manifest.server_id.as_str().to_owned();
        if let Some(snapshot) = state
            .frozen
            .get(&run_key)
            .and_then(|sessions| sessions.get(&server_key))
        {
            if snapshot.binding_hash != manifest.binding_hash
                || snapshot.host_generation != manifest.host_generation
            {
                return Err("MCP binding drift within a frozen Run".into());
            }
            return Ok(snapshot.clone());
        }
        let manager = state
            .production_runs
            .get(&run_key)
            .or(state.manager.as_ref())
            .cloned()
            .ok_or_else(|| {
                "no MCP transport peer is installed for this application generation".to_owned()
            })?;
        let snapshot = manager
            .open_cancellable(manifest.clone(), cancellation)
            .map_err(|error| format!("MCP session for '{server_key}' failed: {error}"))?;
        state
            .frozen
            .entry(run_key)
            .or_default()
            .insert(server_key, snapshot.clone());
        Ok(snapshot)
    }

    /// The discovery snapshots this Run already holds, without contacting any
    /// server.
    ///
    /// Freezing a Chat and assembling a pass have to be immediate, so they read
    /// whatever an earlier call already opened instead of opening anything:
    /// opening a session spawns a process or a socket and may wait for a server
    /// that is slow, asleep or gone, and a development server such as an editor
    /// is started and stopped all day. A server that has not been called yet
    /// therefore contributes no live interface, and the Chat describes it from
    /// the catalog saved in Settings until one exists.
    pub(crate) fn cached_snapshots(&self, run_id: &StableId) -> Vec<McpCapabilitySnapshotV1> {
        self.state
            .lock()
            .ok()
            .and_then(|state| {
                state
                    .frozen
                    .get(run_id.as_str())
                    .map(|sessions| sessions.values().cloned().collect())
            })
            .unwrap_or_default()
    }

    /// The schema hash the session for one server advertises for one tool, or
    /// `None` when that session does not provide the tool.
    ///
    /// Read after `open_frozen`, so it names the session that will answer the
    /// call. The interface a call is dispatched against is the one the server
    /// advertises now: a server this Chat had not reached yet, or one whose tool
    /// changed while the Chat lived, is called with its current schema instead of
    /// being refused for differing from a stored copy.
    pub(crate) fn advertised_schema_hash(
        &self,
        run_id: &StableId,
        server_id: &StableId,
        tool_name: &str,
    ) -> Option<String> {
        self.state.lock().ok().and_then(|state| {
            state
                .frozen
                .get(run_id.as_str())
                .and_then(|sessions| sessions.get(server_id.as_str()))
                .and_then(|snapshot| {
                    snapshot
                        .catalog
                        .tools
                        .iter()
                        .find(|tool| tool.name == tool_name)
                })
                .map(|tool| tool.input_schema_hash.clone())
        })
    }

    /// Invokes exactly one discovered operation on the frozen session.
    pub(crate) fn invoke(
        &self,
        run_id: &StableId,
        server_id: &StableId,
        call: &McpCallV1,
        cancellation: &CancellationToken,
    ) -> Result<McpCallOutcomeV1, McpDispatchErrorV1> {
        let state = self.state.lock().map_err(|_| {
            McpDispatchErrorV1::Rejected("MCP tool runtime lock poisoned".to_owned())
        })?;
        let manager = state
            .production_runs
            .get(run_id.as_str())
            .or(state.manager.as_ref())
            .cloned()
            .ok_or_else(|| {
                McpDispatchErrorV1::Rejected(
                    "no MCP transport peer is installed for this Run".to_owned(),
                )
            })?;
        drop(state);
        match manager.invoke_cancellable(server_id, call, cancellation) {
            Ok(outcome) => Ok(outcome),
            // A transport loss degrades the session, and a degraded session
            // refuses every later call before dispatch. Recover it once here
            // and retry this call, which had not started, so one slow or flaky
            // server cannot brick the Run until the application restarts. The
            // call that lost the transport is never replayed.
            Err(McpSessionError::SessionDegraded) if !cancellation.is_cancelled() => {
                match manager.reconnect_cancellable(server_id, cancellation) {
                    Ok(_) => manager
                        .invoke_cancellable(server_id, call, cancellation)
                        .map_err(|error| {
                            McpDispatchErrorV1::Rejected(format!("MCP call failed: {error}"))
                        }),
                    // The server went away and could not be brought back: it is not
                    // reachable right now, which the model can act on by starting it.
                    Err(error) => Err(McpDispatchErrorV1::Unreachable(format!(
                        "MCP reconnect failed: {error}"
                    ))),
                }
            }
            Err(error) => Err(McpDispatchErrorV1::Rejected(format!(
                "MCP call failed: {error}"
            ))),
        }
    }

    /// Reconnects the degraded sessions for one server across every live Run,
    /// so a Settings reconnect recovers a Chat without restarting the app.
    /// Healthy sessions, and Runs that never opened this server, are untouched.
    /// Returns how many sessions were reconnected.
    pub(crate) fn reconnect(&self, server_id: &StableId) -> Result<usize, String> {
        let managers: Vec<Arc<McpSessionManager>> = {
            let state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            state
                .production_runs
                .values()
                .cloned()
                .chain(state.manager.iter().cloned())
                .collect()
        };
        let mut reconnected = 0usize;
        for manager in managers {
            match manager.is_degraded(server_id) {
                Ok(true) => {
                    manager
                        .reconnect(server_id)
                        .map_err(|error| format!("MCP reconnect failed: {error}"))?;
                    reconnected = reconnected.saturating_add(1);
                }
                Ok(false) => {}
                Err(error) => return Err(format!("MCP reconnect failed: {error}")),
            }
        }
        Ok(reconnected)
    }

    /// Registers the dispatch-scoped cancellation token for one admitted MCP
    /// dispatch and returns it. The scoped id comes from the broker envelope,
    /// so a cancel request can target exactly one session invocation.
    pub(crate) fn register_dispatch_token(
        &self,
        token_id: &StableId,
    ) -> Result<CancellationToken, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
        let token = CancellationToken::default();
        state
            .dispatch_tokens
            .insert(token_id.as_str().to_owned(), token.clone());
        Ok(token)
    }

    /// Drops the scoped cancellation entry once a dispatch settled.
    pub(crate) fn unregister_dispatch_token(&self, token_id: &StableId) {
        if let Ok(mut state) = self.state.lock() {
            state.dispatch_tokens.remove(token_id.as_str());
        }
    }

    /// Session-scoped cancellation: cancels the dispatch token and asks the
    /// session manager to cancel the in-flight invocation through its reserved
    /// control path. Unsupported or lost cancellation never becomes proof
    /// that an effect did not occur — that classification stays with the
    /// session manager's receipts.
    pub(crate) fn cancel_dispatch(
        &self,
        run_id: &StableId,
        token_id: &StableId,
        server_id: &StableId,
        invocation_id: &StableId,
    ) -> Result<McpCancellationReceiptV1, String> {
        let (manager, token) = {
            let state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            (
                state
                    .production_runs
                    .get(run_id.as_str())
                    .or(state.manager.as_ref())
                    .cloned()
                    .ok_or_else(|| {
                        "no MCP transport peer is installed for this application generation"
                            .to_owned()
                    })?,
                state
                    .dispatch_tokens
                    .get(token_id.as_str())
                    .cloned()
                    .ok_or_else(|| "unknown MCP dispatch cancellation scope".to_owned())?,
            )
        };
        token.cancel();
        manager
            .cancel(server_id, invocation_id)
            .map_err(|error| format!("MCP cancellation failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aworkit_capability_host::{
        McpCallKindV1, McpCancellationEvidenceV1, McpCatalogV1, McpDispatchMilestoneV1,
        McpFeatureSetV1, McpInitializeRequestV1, McpInitializeResponseV1, McpPeerCallResultV1,
        McpPeerErrorV1, McpToolDescriptorV1, McpTransportKindV1,
    };
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SERVER: &str = "serv.fixture";
    const TOOL: &str = "echo";

    fn echo_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        })
    }

    fn manifest(generation: ProcessGeneration) -> McpServerManifestV1 {
        McpServerManifestV1 {
            server_id: StableId::parse(SERVER.to_owned()).expect("server id"),
            adapter_version: "test".to_owned(),
            binding_hash: format!("sha256:{}", "c".repeat(64)),
            host_generation: generation,
            configured: true,
            enabled: true,
            core_attested: true,
            transport: McpTransportKindV1::Stdio,
            minimum_protocol_version: 1,
            maximum_protocol_version: 5,
            maximum_in_flight: 1,
            maximum_progress_events: 16,
            secret_slots: Vec::new(),
            workspace_roots: Vec::new(),
        }
    }

    fn call(snapshot: &McpCapabilitySnapshotV1, invocation_id: &str) -> McpCallV1 {
        McpCallV1 {
            invocation_id: StableId::parse(invocation_id.to_owned()).expect("invocation id"),
            kind: McpCallKindV1::Tool,
            name: TOOL.to_owned(),
            expected_schema_hash: Some(snapshot.catalog.tools[0].input_schema_hash.clone()),
            arguments: json!({"text": "hello"}),
            resume: None,
        }
    }

    /// Echoes every call but reports the transport lost on the first one, so the
    /// session degrades exactly as it does after a real request timeout.
    struct LossOncePeer {
        initializations: AtomicUsize,
        calls: AtomicUsize,
    }

    impl LossOncePeer {
        fn new() -> Self {
            Self {
                initializations: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl McpPeerPort for LossOncePeer {
        fn initialize(
            &self,
            _manifest: &McpServerManifestV1,
            _request: &McpInitializeRequestV1,
        ) -> Result<McpInitializeResponseV1, McpPeerErrorV1> {
            self.initializations.fetch_add(1, Ordering::SeqCst);
            let encoded = serde_json::to_vec(&echo_schema()).unwrap_or_default();
            Ok(McpInitializeResponseV1 {
                server_id: StableId::parse(SERVER.to_owned()).expect("server id"),
                protocol_version: 2,
                features: McpFeatureSetV1 {
                    tools: true,
                    resources: false,
                    prompts: false,
                    progress: false,
                    cancellation: false,
                },
                catalog: McpCatalogV1 {
                    tools: vec![McpToolDescriptorV1 {
                        name: TOOL.to_owned(),
                        input_schema_hash: format!("sha256:{:x}", Sha256::digest(encoded)),
                        side_effect_known_read_only: false,
                        annotations: None,
                        description: "Echo the given text.".to_owned(),
                        input_schema: echo_schema(),
                    }],
                    resources: Vec::new(),
                    prompts: Vec::new(),
                },
            })
        }

        fn invoke(
            &self,
            _manifest: &McpServerManifestV1,
            call: &McpCallV1,
        ) -> Result<McpPeerCallResultV1, McpPeerErrorV1> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(McpPeerErrorV1 {
                    code: "transport_lost".to_owned(),
                    message: "scripted transport loss".to_owned(),
                    dispatch: McpDispatchMilestoneV1::Started,
                    pending_input: None,
                    transport_lost: true,
                });
            }
            Ok(McpPeerCallResultV1 {
                result: json!({"echo": call.arguments["text"]}),
                progress: Vec::new(),
            })
        }

        fn cancel(
            &self,
            _manifest: &McpServerManifestV1,
            _invocation_id: &StableId,
        ) -> Result<McpCancellationEvidenceV1, McpPeerErrorV1> {
            Ok(McpCancellationEvidenceV1::Unknown)
        }

        fn close(&self, _manifest: &McpServerManifestV1) -> Result<(), McpPeerErrorV1> {
            Ok(())
        }
    }

    /// A runtime whose only session is degraded by one lost transport.
    fn degraded_runtime() -> (
        McpToolRuntimeV1,
        StableId,
        StableId,
        McpCapabilitySnapshotV1,
        Arc<LossOncePeer>,
    ) {
        let generation = ProcessGeneration(7);
        let runtime = McpToolRuntimeV1::new(generation);
        let peer = Arc::new(LossOncePeer::new());
        runtime
            .install_scripted_peer(peer.clone())
            .expect("scripted peer");
        let run_id = StableId::parse("run.mcp-reconnect".to_owned()).expect("run id");
        let manifest = manifest(generation);
        let server_id = manifest.server_id.clone();
        let snapshot = runtime
            .open_frozen(&run_id, &manifest, &CancellationToken::default())
            .expect("open session");
        let lost_call = call(&snapshot, "invoke.mcp-reconnect.1");
        let lost = runtime
            .invoke(
                &run_id,
                &server_id,
                &lost_call,
                &CancellationToken::default(),
            )
            .expect("call settles");
        assert!(
            lost.result.is_none(),
            "a lost transport returns no result for the interrupted call"
        );
        (runtime, run_id, server_id, snapshot, peer)
    }

    #[test]
    fn assembling_a_run_never_contacts_the_server_and_a_call_does() {
        let generation = ProcessGeneration(9);
        let runtime = McpToolRuntimeV1::new(generation);
        let peer = Arc::new(LossOncePeer::new());
        runtime
            .install_scripted_peer(peer.clone())
            .expect("scripted peer");
        let run_id = StableId::parse("run.mcp-no-contact".to_owned()).expect("run id");
        let manifest = manifest(generation);

        // Installing a Run's transport set is local work, and nothing is known
        // about a server no call has reached.
        runtime
            .prepare_production_run(&run_id, &mut [])
            .expect("install the Run");
        assert!(runtime.cached_snapshots(&run_id).is_empty());
        assert_eq!(
            peer.initializations.load(Ordering::SeqCst),
            0,
            "assembling a pass must not contact a server"
        );

        // The first call is what opens the session, and what it advertises is
        // then readable for the pass that follows.
        let snapshot = runtime
            .open_frozen(&run_id, &manifest, &CancellationToken::default())
            .expect("the call opens the session");
        assert_eq!(peer.initializations.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.cached_snapshots(&run_id).len(), 1);
        assert_eq!(
            runtime.advertised_schema_hash(&run_id, &manifest.server_id, TOOL),
            Some(snapshot.catalog.tools[0].input_schema_hash.clone())
        );
        assert_eq!(
            runtime.advertised_schema_hash(&run_id, &manifest.server_id, "missing"),
            None
        );
    }

    #[test]
    fn a_degraded_session_is_reconnected_before_the_next_call() {
        let (runtime, run_id, server_id, snapshot, peer) = degraded_runtime();
        let next = call(&snapshot, "invoke.mcp-reconnect.2");
        let recovered = runtime
            .invoke(&run_id, &server_id, &next, &CancellationToken::default())
            .expect("the next call recovers the session");
        assert_eq!(recovered.result, Some(json!({"echo": "hello"})));
        assert_eq!(
            peer.initializations.load(Ordering::SeqCst),
            2,
            "initialize runs once to open and once to reconnect"
        );
    }

    #[test]
    fn an_explicit_reconnect_recovers_a_degraded_session_once() {
        let (runtime, run_id, server_id, snapshot, peer) = degraded_runtime();
        assert_eq!(runtime.reconnect(&server_id).expect("reconnect"), 1);
        let next = call(&snapshot, "invoke.mcp-reconnect.2");
        assert_eq!(
            runtime
                .invoke(&run_id, &server_id, &next, &CancellationToken::default())
                .expect("call after reconnect")
                .result,
            Some(json!({"echo": "hello"}))
        );
        assert_eq!(peer.initializations.load(Ordering::SeqCst), 2);
        assert_eq!(
            runtime.reconnect(&server_id).expect("healthy reconnect"),
            0,
            "a healthy session is never reconnected again"
        );
    }
}

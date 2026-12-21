//! Shared, settings-driven MCP tool runtime used by the desktop Agent tool loop.
//!
//! One live runtime per application generation serves every Chat. A server's
//! connection configuration is never frozen into a Chat: each pass and every
//! Settings change resolves the current Settings document, so a changed command,
//! endpoint, credential, tool catalog or enabled state reaches every Chat
//! immediately. Running servers stay running; a changed configuration restarts
//! that server, and ending a task stops its process until it is started again.
//! Tests may install a single scripted peer.

use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aworkit_capability_host::{
    CancellationToken, McpCallOutcomeV1, McpCallV1, McpCancellationReceiptV1,
    McpCapabilitySnapshotV1, McpPeerPort, McpPeerTransportConfigV1, McpServerManifestV1,
    McpSessionError, McpSessionManager, McpTransportEndpointV1, ProductionMcpPeer,
    SecretMaterializationV1,
};
use aworkit_protocol::{ProcessGeneration, StableId};

mod media;
mod names;
mod result;
pub(crate) use media::{project_image_blocks, result_attachments as mcp_result_images};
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

/// One current-Settings server preparation handed from the owning service to
/// the shared runtime: the core-attested manifest, the exact transport endpoint
/// and the already-materialized credential slots. No secret values leave the
/// runtime.
pub(crate) struct McpRunServerPreparationV1 {
    pub manifest: McpServerManifestV1,
    pub endpoint: McpTransportEndpointV1,
    pub materialization: Option<SecretMaterializationV1>,
    /// Everything that must restart a running server when it changes: the
    /// attested transport/credential binding plus the saved server catalog and
    /// options. The runtime keeps the live session while this key is stable.
    pub sync_key: String,
}

/// Bounded, secret-free status of one configured MCP server task.
#[derive(Clone, Debug)]
pub(crate) struct McpServerRuntimeStatusV1 {
    pub server_id: String,
    pub state: &'static str,
    pub running: bool,
    pub detail: Option<String>,
    pub in_flight: usize,
    pub tool_count: usize,
    pub protocol_version: Option<u16>,
    pub started_at_millis: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServerTaskStateV1 {
    Stopped,
    Starting,
    Running,
    Degraded,
    Failed,
}

impl ServerTaskStateV1 {
    fn label(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
        }
    }

    fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Degraded)
    }
}

#[derive(Clone)]
struct ServerSessionV1 {
    manager: Arc<McpSessionManager>,
}

struct ProductionServerV1 {
    manifest: McpServerManifestV1,
    endpoint: McpTransportEndpointV1,
    sync_key: String,
    materialization: Option<SecretMaterializationV1>,
    session: Option<ServerSessionV1>,
    snapshot: Option<McpCapabilitySnapshotV1>,
    state: ServerTaskStateV1,
    detail: Option<String>,
    started_at_millis: Option<u64>,
    desired_running: bool,
    launch: u64,
    cancellation: Option<CancellationToken>,
}

#[derive(Default)]
struct McpToolRuntimeStateV1 {
    scripted_peer: Option<Arc<dyn McpPeerPort>>,
    scripted_manager: Option<Arc<McpSessionManager>>,
    production: BTreeMap<String, ProductionServerV1>,
    /// Scripted-run discovery snapshots: run id -> server id -> snapshot.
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

/// Shared production MCP sessions and task state, plus a scripted test port.
pub(crate) struct McpToolRuntimeV1 {
    generation: ProcessGeneration,
    state: Arc<Mutex<McpToolRuntimeStateV1>>,
    changed: Arc<Condvar>,
}

impl McpToolRuntimeV1 {
    /// Creates an uninstalled runtime. Sessions cannot open until a peer is
    /// installed by the owning service (production) or a test.
    #[must_use]
    pub(crate) fn new(generation: ProcessGeneration) -> Self {
        Self {
            generation,
            state: Arc::new(Mutex::new(McpToolRuntimeStateV1::default())),
            changed: Arc::new(Condvar::new()),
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
            .scripted_peer
            .is_none())
    }

    fn install(&self, peer: Arc<dyn McpPeerPort>) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
        if state.scripted_peer.is_some() {
            return Err(
                "an MCP transport peer is already installed for this application generation".into(),
            );
        }
        let manager = Arc::new(McpSessionManager::new(self.generation, peer.clone()));
        state.scripted_peer = Some(peer);
        state.scripted_manager = Some(manager);
        Ok(())
    }

    pub(crate) fn uses_scripted_peer(&self) -> Result<bool, String> {
        Ok(self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?
            .scripted_manager
            .is_some())
    }

    fn build_session(
        generation: ProcessGeneration,
        manifest: &McpServerManifestV1,
        endpoint: &McpTransportEndpointV1,
        materialization: Option<SecretMaterializationV1>,
    ) -> Result<ServerSessionV1, String> {
        let config = McpPeerTransportConfigV1 {
            server_id: manifest.server_id.clone(),
            binding_hash: manifest.binding_hash.clone(),
            endpoint: endpoint.clone(),
        };
        let peer = Arc::new(
            ProductionMcpPeer::with_limits(vec![config], super::mcp::production_peer_limits())
                .map_err(|error| error.to_string())?,
        );
        if let Some(materialization) = materialization {
            peer.stage_materialized_secrets(&manifest.server_id, materialization)
                .map_err(|error| error.to_string())?;
        }
        Ok(ServerSessionV1 {
            manager: Arc::new(McpSessionManager::new(generation, peer)),
        })
    }

    fn spawn_start(
        &self,
        server_id: String,
        manifest: McpServerManifestV1,
        session: ServerSessionV1,
        launch: u64,
        cancellation: CancellationToken,
    ) {
        let state = Arc::clone(&self.state);
        let changed = Arc::clone(&self.changed);
        let thread_server_id = server_id.clone();
        let result = std::thread::Builder::new()
            .name(format!("aworkit-mcp-{server_id}"))
            .spawn(move || {
                let opened = session.manager.open_cancellable(manifest, &cancellation);
                let mut close_unused = false;
                if let Ok(mut guard) = state.lock() {
                    let still_current = guard
                        .production
                        .get(&thread_server_id)
                        .is_some_and(|entry| {
                            entry.launch == launch && entry.desired_running
                        });
                    match opened {
                        Ok(snapshot) if still_current => {
                            if let Some(entry) = guard.production.get_mut(&thread_server_id) {
                                entry.snapshot = Some(snapshot);
                                entry.state = ServerTaskStateV1::Running;
                                entry.detail = None;
                                entry.started_at_millis = Some(now_millis());
                                entry.cancellation = None;
                            }
                        }
                        Ok(_) => close_unused = true,
                        Err(error) if still_current => {
                            if let Some(entry) = guard.production.get_mut(&thread_server_id) {
                                entry.snapshot = None;
                                entry.state = ServerTaskStateV1::Failed;
                                entry.detail = Some(error.to_string());
                                entry.cancellation = None;
                                entry.started_at_millis = None;
                            }
                        }
                        Err(_) => {}
                    }
                } else {
                    close_unused = true;
                }
                if close_unused
                    && let Ok(id) = StableId::parse(thread_server_id)
                {
                    let _ = session.manager.close(&id);
                }
                changed.notify_all();
            });
        if result.is_err() {
            if let Ok(mut guard) = self.state.lock()
                && let Some(entry) = guard.production.get_mut(&server_id)
                && entry.launch == launch
            {
                entry.state = ServerTaskStateV1::Failed;
                entry.detail = Some("MCP server start task could not be created".to_owned());
                entry.cancellation = None;
            }
            self.changed.notify_all();
        }
    }

    /// Reconciles the shared runtime with the current Settings servers.
    ///
    /// Unchanged servers keep their live session untouched. Servers that were
    /// added or whose command/endpoint/credential binding changed are rebuilt
    /// and restarted immediately. Removed or disabled servers are stopped and
    /// their process is released. Every enabled server ends up running (or
    /// starting/failed) after this call.
    pub(crate) fn sync_servers(
        &self,
        servers: &mut [McpRunServerPreparationV1],
    ) -> Result<(Vec<McpCapabilitySnapshotV1>, Vec<String>), String> {
        if self.uses_scripted_peer()? {
            return Ok((self.cached_snapshots_for_production(), Vec::new()));
        }
        let mut warnings = Vec::new();
        let mut incoming = BTreeMap::new();
        for server in servers.iter_mut() {
            let mut manifest = server.manifest.clone();
            manifest.host_generation = self.generation;
            incoming.insert(
                manifest.server_id.as_str().to_owned(),
                (
                    manifest,
                    server.endpoint.clone(),
                    server.materialization.take(),
                    server.sync_key.clone(),
                ),
            );
        }
        let mut pending_starts = Vec::new();
        let mut removed = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            let existing_ids = state.production.keys().cloned().collect::<Vec<_>>();
            for id in existing_ids {
                if !incoming.contains_key(&id)
                    && let Some(old) = state.production.remove(&id)
                {
                    removed.push(old);
                }
            }
            for (id, (manifest, endpoint, materialization, sync_key)) in incoming {
                let unchanged = state.production.get(&id).is_some_and(|entry| {
                    entry.sync_key == sync_key
                        && entry.manifest.binding_hash == manifest.binding_hash
                        && entry.manifest.transport == manifest.transport
                        && entry.endpoint == endpoint
                });
                if unchanged {
                    if let Some(entry) = state.production.get_mut(&id) {
                        entry.manifest = manifest;
                    }
                    continue;
                }
                if let Some(old) = state.production.remove(&id) {
                    removed.push(old);
                }
                let mut entry = ProductionServerV1 {
                    manifest: manifest.clone(),
                    endpoint: endpoint.clone(),
                    sync_key,
                    materialization: materialization.clone(),
                    session: None,
                    snapshot: None,
                    state: ServerTaskStateV1::Stopped,
                    detail: None,
                    started_at_millis: None,
                    desired_running: true,
                    launch: 1,
                    cancellation: None,
                };
                match Self::build_session(self.generation, &manifest, &endpoint, materialization) {
                    Ok(session) => {
                        let cancel = CancellationToken::default();
                        entry.session = Some(session.clone());
                        entry.state = ServerTaskStateV1::Starting;
                        entry.cancellation = Some(cancel.clone());
                        let launch = entry.launch;
                        state.production.insert(id.clone(), entry);
                        pending_starts.push((id, manifest, session, launch, cancel));
                    }
                    Err(error) => {
                        entry.state = ServerTaskStateV1::Failed;
                        entry.detail = Some(error.clone());
                        entry.desired_running = false;
                        warnings.push(format!(
                            "MCP server '{id}' could not be configured: {error}"
                        ));
                        state.production.insert(id, entry);
                    }
                }
            }
        }
        drop(removed_into_cleanup(removed));
        for (id, manifest, session, launch, cancel) in pending_starts {
            self.spawn_start(id, manifest, session, launch, cancel);
        }
        self.changed.notify_all();
        Ok((self.cached_snapshots_for_production(), warnings))
    }

    fn cached_snapshots_for_production(&self) -> Vec<McpCapabilitySnapshotV1> {
        self.state
            .lock()
            .ok()
            .map(|state| {
                state
                    .production
                    .values()
                    .filter_map(|entry| entry.snapshot.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Installs/refreshes the current Settings servers for the shared runtime.
    /// Existing live sessions of unchanged servers stay untouched; the
    /// currently cached snapshots are returned.
    #[cfg(test)]
    pub(crate) fn prepare_production_run(
        &self,
        _run_id: &StableId,
        servers: &mut [McpRunServerPreparationV1],
    ) -> Result<(), String> {
        self.sync_servers(servers).map(|_| ())
    }

    /// Current binding hashes of the live production servers, keyed by server id.
    #[cfg(test)]
    pub(crate) fn binding_hashes(&self) -> BTreeMap<String, String> {
        self.state
            .lock()
            .ok()
            .map(|state| {
                state
                    .production
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.manifest.binding_hash.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Current sync keys (transport binding plus Settings catalog/options) of
    /// the live production servers, keyed by server id.
    pub(crate) fn sync_keys(&self) -> BTreeMap<String, String> {
        self.state
            .lock()
            .ok()
            .map(|state| {
                state
                    .production
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.sync_key.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Opens the server from the current Settings binding. A server that is
    /// starting is awaited; a stopped or failed server is started on demand.
    pub(crate) fn open_current(
        &self,
        server_id: &StableId,
        cancellation: &CancellationToken,
    ) -> Result<McpCapabilitySnapshotV1, String> {
        loop {
            if cancellation.is_cancelled() {
                return Err("MCP initialization cancelled".to_owned());
            }
            enum Action {
                Return(McpCapabilitySnapshotV1),
                Wait,
                Start {
                    session: ServerSessionV1,
                    manifest: McpServerManifestV1,
                    launch: u64,
                    cancel: CancellationToken,
                },
            }
            let action = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
                let Some(entry) = state.production.get_mut(server_id.as_str()) else {
                    return Err(format!(
                        "MCP server '{server_id}' is not configured or enabled in Settings → MCP"
                    ));
                };
                match entry.state {
                    ServerTaskStateV1::Running | ServerTaskStateV1::Degraded => {
                        if let Some(snapshot) = &entry.snapshot {
                            Action::Return(snapshot.clone())
                        } else {
                            let old = entry.session.take();
                            drop(old);
                            let session = Self::build_session(
                                self.generation,
                                &entry.manifest,
                                &entry.endpoint,
                                entry.materialization.clone(),
                            )?;
                            let cancel = CancellationToken::default();
                            entry.launch = entry.launch.wrapping_add(1);
                            let launch = entry.launch;
                            entry.session = Some(session.clone());
                            entry.cancellation = Some(cancel.clone());
                            entry.state = ServerTaskStateV1::Starting;
                            entry.detail = None;
                            entry.desired_running = true;
                            Action::Start {
                                session,
                                manifest: entry.manifest.clone(),
                                launch,
                                cancel,
                            }
                        }
                    }
                    ServerTaskStateV1::Starting => Action::Wait,
                    ServerTaskStateV1::Stopped | ServerTaskStateV1::Failed => {
                        let old = entry.session.take();
                        drop(old);
                        let session = Self::build_session(
                            self.generation,
                            &entry.manifest,
                            &entry.endpoint,
                            entry.materialization.clone(),
                        )?;
                        let cancel = CancellationToken::default();
                        entry.launch = entry.launch.wrapping_add(1);
                        let launch = entry.launch;
                        entry.session = Some(session.clone());
                        entry.cancellation = Some(cancel.clone());
                        entry.state = ServerTaskStateV1::Starting;
                        entry.detail = None;
                        entry.desired_running = true;
                        Action::Start {
                            session,
                            manifest: entry.manifest.clone(),
                            launch,
                            cancel,
                        }
                    }
                }
            };
            match action {
                Action::Return(snapshot) => return Ok(snapshot),
                Action::Wait => {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
                    let _ = self
                        .changed
                        .wait_timeout(guard, Duration::from_millis(100))
                        .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
                }
                Action::Start {
                    session,
                    manifest,
                    launch,
                    cancel,
                } => {
                    let opened = session.manager.open_cancellable(manifest, &cancel);
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
                    let still_current = state
                        .production
                        .get(server_id.as_str())
                        .is_some_and(|entry| entry.launch == launch);
                    match opened {
                        Ok(snapshot) => {
                            if still_current {
                                if let Some(entry) = state.production.get_mut(server_id.as_str()) {
                                    entry.snapshot = Some(snapshot.clone());
                                    entry.state = ServerTaskStateV1::Running;
                                    entry.detail = None;
                                    entry.started_at_millis = Some(now_millis());
                                    entry.cancellation = None;
                                }
                                drop(state);
                                self.changed.notify_all();
                                return Ok(snapshot);
                            }
                            drop(state);
                            let _ = session.manager.close(server_id);
                        }
                        Err(error) => {
                            let message = format!(
                                "MCP server '{server_id}' could not be started: {error}"
                            );
                            if still_current {
                                if let Some(entry) = state.production.get_mut(server_id.as_str()) {
                                    entry.snapshot = None;
                                    entry.state = ServerTaskStateV1::Failed;
                                    entry.detail = Some(message.clone());
                                    entry.cancellation = None;
                                }
                            }
                            drop(state);
                            self.changed.notify_all();
                            return Err(message);
                        }
                    }
                }
            }
        }
    }

    /// Opens or reuses the current server session. Scripted tests keep their
    /// run-keyed manifest behavior; production always uses current Settings.
    pub(crate) fn open_frozen(
        &self,
        run_id: &StableId,
        manifest: &McpServerManifestV1,
        cancellation: &CancellationToken,
    ) -> Result<McpCapabilitySnapshotV1, String> {
        let scripted = {
            let state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            state.scripted_manager.is_some()
        };
        if !scripted {
            return self.open_current(&manifest.server_id, cancellation);
        }
        let state = self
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
            .scripted_manager
            .clone()
            .ok_or_else(|| {
                "no MCP transport peer is installed for this application generation".to_owned()
            })?;
        drop(state);
        let snapshot = manager
            .open_cancellable(manifest.clone(), cancellation)
            .map_err(|error| format!("MCP session for '{server_key}' failed: {error}"))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
        state
            .frozen
            .entry(run_key)
            .or_default()
            .insert(server_key, snapshot.clone());
        Ok(snapshot)
    }

    /// The discovery snapshots the live runtime already holds, without
    /// contacting any server.
    pub(crate) fn cached_snapshots(&self, run_id: &StableId) -> Vec<McpCapabilitySnapshotV1> {
        let scripted = self
            .state
            .lock()
            .ok()
            .map(|state| state.scripted_manager.is_some())
            .unwrap_or(false);
        if scripted {
            return self
                .state
                .lock()
                .ok()
                .and_then(|state| {
                    state
                        .frozen
                        .get(run_id.as_str())
                        .map(|sessions| sessions.values().cloned().collect())
                })
                .unwrap_or_default();
        }
        self.cached_snapshots_for_production()
    }

    /// The schema hash the session for one server advertises for one tool, or
    /// `None` when that session does not provide the tool.
    pub(crate) fn advertised_schema_hash(
        &self,
        run_id: &StableId,
        server_id: &StableId,
        tool_name: &str,
    ) -> Option<String> {
        let state = self.state.lock().ok()?;
        if state.scripted_manager.is_some() {
            return state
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
                .map(|tool| tool.input_schema_hash.clone());
        }
        state
            .production
            .get(server_id.as_str())
            .and_then(|entry| entry.snapshot.as_ref())
            .and_then(|snapshot| {
                snapshot
                    .catalog
                    .tools
                    .iter()
                    .find(|tool| tool.name == tool_name)
            })
            .map(|tool| tool.input_schema_hash.clone())
    }

    /// Invokes exactly one discovered operation on the live session.
    pub(crate) fn invoke(
        &self,
        run_id: &StableId,
        server_id: &StableId,
        call: &McpCallV1,
        cancellation: &CancellationToken,
    ) -> Result<McpCallOutcomeV1, McpDispatchErrorV1> {
        let manager = {
            let state = self.state.lock().map_err(|_| {
                McpDispatchErrorV1::Rejected("MCP tool runtime lock poisoned".to_owned())
            })?;
            if let Some(manager) = &state.scripted_manager {
                manager.clone()
            } else {
                let entry = state.production.get(server_id.as_str()).ok_or_else(|| {
                    McpDispatchErrorV1::Rejected(format!(
                        "MCP server '{server_id}' is not configured or enabled in Settings → MCP"
                    ))
                })?;
                entry
                    .session
                    .as_ref()
                    .map(|session| session.manager.clone())
                    .ok_or_else(|| {
                        McpDispatchErrorV1::Unreachable(format!(
                            "MCP server '{server_id}' is not running"
                        ))
                    })?
            }
        };
        let _ = run_id;
        match manager.invoke_cancellable(server_id, call, cancellation) {
            Ok(outcome) => Ok(outcome),
            // A transport loss degrades the session, and a degraded session
            // refuses every later call before dispatch. Recover it once here
            // and retry this call, which had not started, so one slow or flaky
            // server cannot brick the Chat until the application restarts. The
            // call that lost the transport is never replayed.
            Err(McpSessionError::SessionDegraded) if !cancellation.is_cancelled() => {
                match manager.reconnect_cancellable(server_id, cancellation) {
                    Ok(snapshot) => {
                        if let Ok(mut state) = self.state.lock()
                            && let Some(entry) = state.production.get_mut(server_id.as_str())
                        {
                            entry.snapshot = Some(snapshot);
                            entry.state = ServerTaskStateV1::Running;
                            entry.detail = None;
                        }
                        self.changed.notify_all();
                        manager
                            .invoke_cancellable(server_id, call, cancellation)
                            .map_err(|error| {
                                McpDispatchErrorV1::Rejected(format!("MCP call failed: {error}"))
                            })
                    }
                    // The server went away and could not be brought back: it is not
                    // reachable right now, which the model can act on by starting it.
                    Err(error) => {
                        if let Ok(mut state) = self.state.lock()
                            && let Some(entry) = state.production.get_mut(server_id.as_str())
                        {
                            entry.state = ServerTaskStateV1::Degraded;
                            entry.detail = Some(error.to_string());
                        }
                        self.changed.notify_all();
                        Err(McpDispatchErrorV1::Unreachable(format!(
                            "MCP reconnect failed: {error}"
                        )))
                    }
                }
            }
            Err(error) => Err(McpDispatchErrorV1::Rejected(format!(
                "MCP call failed: {error}"
            ))),
        }
    }

    /// Reconnects degraded sessions for one server. Healthy or stopped servers
    /// are untouched. Returns how many sessions were reconnected.
    pub(crate) fn reconnect(&self, server_id: &StableId) -> Result<usize, String> {
        let manager = {
            let state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            if let Some(manager) = &state.scripted_manager {
                Some(manager.clone())
            } else {
                state
                    .production
                    .get(server_id.as_str())
                    .and_then(|entry| entry.session.as_ref())
                    .map(|session| session.manager.clone())
            }
        };
        let Some(manager) = manager else {
            return Ok(0);
        };
        match manager.is_degraded(server_id) {
            Ok(true) => {
                let snapshot = manager
                    .reconnect(server_id)
                    .map_err(|error| format!("MCP reconnect failed: {error}"))?;
                if let Ok(mut state) = self.state.lock()
                    && let Some(entry) = state.production.get_mut(server_id.as_str())
                {
                    entry.snapshot = Some(snapshot);
                    entry.state = ServerTaskStateV1::Running;
                    entry.detail = None;
                }
                self.changed.notify_all();
                Ok(1)
            }
            Ok(false) => Ok(0),
            Err(error) => Err(format!("MCP reconnect failed: {error}")),
        }
    }

    /// Restarts one server from its current Settings binding, releasing its
    /// previous process. The start runs in the background; status reports
    /// `starting` until initialization settles.
    pub(crate) fn restart_server(&self, server_id: &StableId) -> Result<(), String> {
        let (manifest, endpoint, materialization, launch, old) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            let Some(entry) = state.production.get_mut(server_id.as_str()) else {
                return Err(format!(
                    "MCP server '{server_id}' is not configured or enabled in Settings → MCP"
                ));
            };
            entry.launch = entry.launch.wrapping_add(1);
            if let Some(cancellation) = entry.cancellation.take() {
                cancellation.cancel();
            }
            entry.snapshot = None;
            entry.state = ServerTaskStateV1::Starting;
            entry.detail = None;
            entry.started_at_millis = None;
            entry.desired_running = true;
            (
                entry.manifest.clone(),
                entry.endpoint.clone(),
                entry.materialization.clone(),
                entry.launch,
                entry.session.take(),
            )
        };
        if let Some(old) = old {
            release_session(old, server_id.as_str().to_owned());
        }
        let session = match Self::build_session(
            self.generation,
            &manifest,
            &endpoint,
            materialization,
        ) {
            Ok(session) => session,
            Err(error) => {
                if let Ok(mut state) = self.state.lock()
                    && let Some(entry) = state.production.get_mut(server_id.as_str())
                    && entry.launch == launch
                {
                    entry.state = ServerTaskStateV1::Failed;
                    entry.detail = Some(error.clone());
                    entry.desired_running = false;
                }
                self.changed.notify_all();
                return Err(format!(
                    "MCP server '{server_id}' could not be restarted: {error}"
                ));
            }
        };
        let cancellation = CancellationToken::default();
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            let Some(entry) = state.production.get_mut(server_id.as_str()) else {
                return Err(format!(
                    "MCP server '{server_id}' is no longer configured in Settings → MCP"
                ));
            };
            if entry.launch != launch {
                return Ok(());
            }
            entry.session = Some(session.clone());
            entry.cancellation = Some(cancellation.clone());
            entry.state = ServerTaskStateV1::Starting;
        }
        self.changed.notify_all();
        self.spawn_start(
            server_id.as_str().to_owned(),
            manifest,
            session,
            launch,
            cancellation,
        );
        Ok(())
    }

    /// Ends one server task, releasing its process. The next call or Restart
    /// starts it again with the current Settings binding.
    pub(crate) fn stop_server(&self, server_id: &StableId) -> Result<(), String> {
        let old = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "MCP tool runtime lock poisoned".to_owned())?;
            let Some(entry) = state.production.get_mut(server_id.as_str()) else {
                return Ok(());
            };
            entry.launch = entry.launch.wrapping_add(1);
            if let Some(cancellation) = entry.cancellation.take() {
                cancellation.cancel();
            }
            entry.desired_running = false;
            entry.snapshot = None;
            entry.state = ServerTaskStateV1::Stopped;
            entry.detail = None;
            entry.started_at_millis = None;
            entry.session.take()
        };
        if let Some(old) = old {
            release_session(old, server_id.as_str().to_owned());
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Bounded lifecycle statuses for every server in the shared runtime.
    pub(crate) fn server_statuses(&self) -> Vec<McpServerRuntimeStatusV1> {
        let Ok(state) = self.state.lock() else {
            return Vec::new();
        };
        state
            .production
            .iter()
            .map(|(id, entry)| {
                let health = entry.session.as_ref().and_then(|session| {
                    StableId::parse(id.clone())
                        .ok()
                        .and_then(|stable| session.manager.health(&stable).ok())
                });
                let degraded = health.as_ref().is_some_and(|health| health.degraded);
                let task_state = if degraded {
                    ServerTaskStateV1::Degraded
                } else {
                    entry.state
                };
                McpServerRuntimeStatusV1 {
                    server_id: id.clone(),
                    state: task_state.label(),
                    running: task_state.is_running(),
                    detail: if degraded {
                        Some("Connection degraded; reconnect or restart the server.".to_owned())
                    } else {
                        entry.detail.clone()
                    },
                    in_flight: health.map_or(0, |health| health.in_flight),
                    tool_count: entry
                        .snapshot
                        .as_ref()
                        .map_or(0, |snapshot| snapshot.catalog.tools.len()),
                    protocol_version: entry
                        .snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.protocol_version),
                    started_at_millis: entry.started_at_millis,
                }
            })
            .collect()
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
            let manager = if let Some(manager) = &state.scripted_manager {
                manager.clone()
            } else {
                state
                    .production
                    .get(server_id.as_str())
                    .and_then(|entry| entry.session.as_ref())
                    .map(|session| session.manager.clone())
                    .ok_or_else(|| {
                        format!("MCP server '{server_id}' is not configured or running")
                    })?
            };
            let token = state
                .dispatch_tokens
                .get(token_id.as_str())
                .cloned()
                .ok_or_else(|| "unknown MCP dispatch cancellation scope".to_owned())?;
            let _ = run_id;
            (manager, token)
        };
        token.cancel();
        manager
            .cancel(server_id, invocation_id)
            .map_err(|error| format!("MCP cancellation failed: {error}"))
    }
}

fn release_session(session: ServerSessionV1, server_id: String) {
    let _ = std::thread::Builder::new()
        .name("aworkit-mcp-stop".to_owned())
        .spawn(move || {
            if let Ok(id) = StableId::parse(server_id) {
                let _ = session.manager.close(&id);
            }
        });
}

fn removed_into_cleanup(mut removed: Vec<ProductionServerV1>) -> Vec<ProductionServerV1> {
    for entry in &mut removed {
        if let Some(session) = entry.session.take() {
            release_session(session, entry.manifest.server_id.as_str().to_owned());
        }
    }
    removed
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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

    #[test]
    fn production_runtime_tracks_task_state_and_can_restart_and_stop() {
        use aworkit_capability_host::McpStdioTransportConfigV1;
        use std::path::PathBuf;
        use std::time::{Duration, Instant};

        let generation = ProcessGeneration(11);
        let runtime = McpToolRuntimeV1::new(generation);
        let manifest = manifest(generation);
        let server_id = manifest.server_id.clone();
        let endpoint = McpTransportEndpointV1::Stdio(McpStdioTransportConfigV1 {
            executable: PathBuf::from("aworkit-nonexistent-mcp-fixture-command"),
            arguments: Vec::new(),
            working_directory: None,
            public_environment: Default::default(),
        });
        let mut servers = vec![McpRunServerPreparationV1 {
            manifest: manifest.clone(),
            endpoint,
            materialization: None,
            sync_key: manifest.binding_hash.clone(),
        }];
        runtime.sync_servers(&mut servers).expect("sync servers");
        let wait_for = |expected: &str| {
            let started = Instant::now();
            loop {
                let statuses = runtime.server_statuses();
                let status = statuses
                    .iter()
                    .find(|status| status.server_id == server_id.as_str())
                    .expect("server status exists");
                if status.state == expected {
                    return status.clone();
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "server state stayed '{}' instead of '{expected}'",
                    status.state
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let failed = wait_for("failed");
        assert!(!failed.running);
        assert!(failed.detail.is_some());
        assert_eq!(
            runtime
                .binding_hashes()
                .get(server_id.as_str())
                .map(String::as_str),
            Some(manifest.binding_hash.as_str())
        );

        runtime.restart_server(&server_id).expect("restart");
        let restarted = wait_for("failed");
        assert!(!restarted.running);

        runtime.stop_server(&server_id).expect("stop");
        let stopped = wait_for("stopped");
        assert!(!stopped.running);
    }
}

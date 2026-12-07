//! The local HTTP trigger source.
//!
//! A Resident's `api` source is not a thread and not a second executor: it is a
//! permission for an external program to put a prompt into the Resident's queue.
//! This module owns exactly that adapter.
//!
//! Lifecycle, reconciled from the supervisor tick (specification §7):
//!
//! - one listener for all Residents, started whenever at least one enabled `api`
//!   source exists, whatever the owning Resident's state: a paused Resident must
//!   still list, still answer health, and still answer 409 with its state, so a
//!   pause never blacks the API out. A completed Resident is excluded because
//!   its own row rule disables its sources;
//! - stopped when no enabled `api` source remains, when the bind fails, or when
//!   the runtime is dropped;
//! - a bind failure pauses every dispatchable Resident that owns an enabled
//!   `api` source with reason `dependency` and a readable detail, and latches
//!   the registry so later ticks do not retry the occupied port. A Resume, or
//!   creating, editing or deleting an `api` source, clears the latch once;
//! - editing a source never restarts a listener that is already bound, because
//!   the binding is global (loopback address plus port) and a source edit cannot
//!   change it;
//! - the binding is `127.0.0.1:8765` and nothing else. The specification makes
//!   LAN binding opt-in and no opt-in setting exists yet, so v1 is loopback-only
//!   and there is no port seam either: the port is a constant, not a preference.
//!
//! Admission goes through `ResidentStore::admit`, so idempotency replay, group
//! supersede and the pending-depth bound behave exactly as they do for the
//! interval and watch sources. Nothing here dispatches a pass: an admitted row
//! waits for the supervisor's claim like any other trigger.
//!
//! Results are retained per Resident for the 200 most recent settled prompts or
//! seven days, whichever ends first, and are pruned on admission and on
//! completion. Pruning removes operational rows only; the canonical conversation
//! is untouched.
//!
//! Callbacks are reports, never part of settlement: the delivery scan reads
//! settled rows on the same tick and hands them to one worker thread. See
//! [`callback`].

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard},
};

use aworkit_local_store::{PauseReason, ResidentSourceKind, ResidentState, now_epoch_ms};
use serde_json::json;

use super::super::super::digest::digest_bytes;
use super::super::super::history::now_label;
use super::super::super::service::DesktopRuntime;
use super::super::pass;
use super::super::types::RESIDENT_BRANCH_ID;
use callback::CallbackJob;

mod callback;
mod model;
mod routes;
mod server;
#[cfg(test)]
mod tests;

/// The port of the local API. There is no settings seam in this iteration, so
/// this is a fixed decision rather than a default: 8765 on loopback only.
pub(crate) const DEFAULT_API_PORT: u16 = 8765;
/// How many settled prompts one Resident keeps, at most.
pub(crate) const RETAINED_TERMINAL_PROMPTS: u32 = 200;
/// How long a settled prompt row is kept, at most (seven days).
pub(crate) const TERMINAL_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Longest pause detail kept from a bind failure, in bytes.
const MAX_PAUSE_DETAIL_BYTES: usize = 2 * 1024;

/// The listener and the callback worker, both in memory only.
///
/// Lives on [`DesktopRuntime`] like the watch registry: the snapshot reports the
/// address of the listener that is up right now, and no part of this is durable
/// evidence. Dropping the last handle stops and joins every thread it owns.
#[derive(Clone, Default)]
pub(crate) struct HttpRegistry {
    state: Arc<Mutex<RegistryState>>,
}

#[derive(Default)]
struct RegistryState {
    /// The bound listener, if one is up.
    running: Option<server::RunningServer>,
    /// The port to bind. `None` means [`DEFAULT_API_PORT`]; tests ask for an
    /// ephemeral port so they never collide with a real instance.
    port: Option<u16>,
    /// The callback worker, started on the first callback that must be posted.
    callbacks: Option<callback::CallbackDispatcher>,
    /// Settled prompts already reported in this process.
    dispatched_callbacks: HashSet<String>,
    /// True after a failed bind: no later tick retries the port until a user
    /// action clears it. Without this latch the api source keeps wanting the
    /// listener and every 250 ms tick would fight for the same occupied port.
    bind_blocked: bool,
    /// How often this process tried to bind. Test-only.
    #[cfg(test)]
    bind_attempts: usize,
}

/// What one reconciliation pass must do about the listener.
enum Plan {
    Idle,
    Start(u16),
    Stop(server::RunningServer),
}

impl HttpRegistry {
    /// The address the snapshot publishes, or `None` while no listener is up.
    pub(crate) fn address(&self) -> Option<String> {
        self.lock()
            .running
            .as_ref()
            .map(|server| format!("http://{}", server.display_address()))
    }

    /// The bound address right now, without a scheme. Used by tests.
    #[cfg(test)]
    pub(crate) fn bound_address(&self) -> Option<std::net::SocketAddr> {
        self.lock()
            .running
            .as_ref()
            .map(server::RunningServer::address)
    }

    /// Binds an ephemeral port on the next start instead of the fixed one.
    #[cfg(test)]
    pub(crate) fn listen_on_ephemeral_port(&self) {
        self.lock().port = Some(0);
    }

    /// Binds one explicit port on the next start. Used to provoke a conflict.
    #[cfg(test)]
    pub(crate) fn listen_on(&self, port: u16) {
        self.lock().port = Some(port);
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Decides what the listener must do now.
    ///
    /// `wanted` is "at least one enabled api source exists" (specification §7),
    /// not "some Resident is idle": a paused Resident must still answer 409 and
    /// must still be listed, so pausing a Resident never removes the API.
    ///
    /// A failed bind latches until a user action clears it, so ticks never
    /// hammer an occupied port. Losing the last api source clears the latch as
    /// well, because a later source re-add is a new attempt.
    fn plan(&self, wanted: bool) -> Plan {
        let mut state = self.lock();
        if !wanted {
            state.bind_blocked = false;
            return match state.running.take() {
                Some(server) => Plan::Stop(server),
                None => Plan::Idle,
            };
        }
        if state.running.is_some() || state.bind_blocked {
            return Plan::Idle;
        }
        Plan::Start(state.port.unwrap_or(DEFAULT_API_PORT))
    }

    /// Records that this process is about to try the port.
    fn note_bind_attempt(&self) {
        #[cfg(test)]
        {
            self.lock().bind_attempts += 1;
        }
    }

    /// Latches a failed bind so later ticks do not retry it.
    fn mark_bind_blocked(&self) {
        self.lock().bind_blocked = true;
    }

    /// Forgets a failed bind so the next tick tries the port once more.
    ///
    /// Called by the user actions that can plausibly fix a conflict: resuming a
    /// Resident, and creating, editing or deleting an api source.
    pub(crate) fn clear_bind_block(&self) {
        self.lock().bind_blocked = false;
    }

    /// How often this process tried to bind. Used by the conflict test.
    #[cfg(test)]
    pub(crate) fn bind_attempts(&self) -> usize {
        self.lock().bind_attempts
    }

    /// Installs a freshly bound listener, never a second one.
    fn install(&self, server: server::RunningServer) {
        let mut state = self.lock();
        if state.running.is_some() {
            // Another reconciliation won; dropping `server` closes this one.
            drop(state);
            return;
        }
        state.running = Some(server);
    }

    /// Hands one settled prompt to the callback worker.
    ///
    /// Returns `false` when this prompt was already reported, so a repeated scan
    /// of the same settled row never sends a second report.
    fn enqueue_callback(&self, item_id: &str, job: CallbackJob) -> bool {
        let mut state = self.lock();
        if state.dispatched_callbacks.contains(item_id) {
            return false;
        }
        if state.callbacks.is_none() {
            match callback::CallbackDispatcher::start() {
                Ok(dispatcher) => state.callbacks = Some(dispatcher),
                Err(error) => {
                    // Without a worker the report would be lost silently, so the
                    // identity stays unmarked and the next tick tries again.
                    eprintln!("aworkit: {error}");
                    return false;
                }
            }
        }
        let Some(dispatcher) = state.callbacks.as_ref() else {
            return false;
        };
        let sender = dispatcher.sender();
        state.dispatched_callbacks.insert(item_id.to_owned());
        if sender.send(job).is_err() {
            eprintln!("aworkit: the Resident callback worker is not running");
        }
        true
    }

    /// Forgets report identities whose rows no longer exist, so the in-memory
    /// set stays bounded by the retained prompts instead of by uptime.
    fn retain_callbacks(&self, seen: &HashSet<String>) {
        self.lock()
            .dispatched_callbacks
            .retain(|item_id| seen.contains(item_id));
    }
}

/// Reconciles the listener and the callback scan for one supervisor tick.
///
/// A failure is reported and never stops the tick: the dispatch of already
/// queued work must survive a broken API.
pub(crate) fn reconcile(runtime: &Arc<Mutex<DesktopRuntime>>) {
    let dependents = match api_source_owners(runtime) {
        Ok(dependents) => dependents,
        Err(error) => {
            eprintln!("aworkit: Resident API reconciliation failed: {error}");
            callback::dispatch_pending(runtime);
            return;
        }
    };
    if let Err(detail) = sync_listener(runtime, !dependents.is_empty()) {
        pause_dependents(runtime, &dependents, &detail);
    }
    callback::dispatch_pending(runtime);
}

/// Applies the result-retention rule to one Resident.
///
/// Called where a result is created: by the API admission route and by pass
/// settlement. It removes settled queue rows only, so the canonical conversation
/// keeps every event.
pub(crate) fn prune_results(store: &aworkit_local_store::ResidentStore, chat_id: &str) {
    if let Err(error) = store.prune_terminal(
        chat_id,
        RESIDENT_BRANCH_ID,
        RETAINED_TERMINAL_PROMPTS,
        TERMINAL_RETENTION_MS,
        now_epoch_ms(),
    ) {
        eprintln!("aworkit: could not prune retained Resident results: {error}");
    }
}

/// The Residents that own an enabled api source right now.
///
/// State is deliberately not part of this rule: specification §7 binds the
/// server whenever an enabled api source exists, so a paused Resident still
/// lists, still answers health, and still answers 409 with its state instead of
/// refusing the connection. A completed Resident is excluded by its own row
/// rule, which disables its sources. Each Chat appears at most once however
/// many api sources it owns.
fn api_source_owners(runtime: &Arc<Mutex<DesktopRuntime>>) -> Result<Vec<String>, String> {
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    let mut dependents = Vec::new();
    for record in core
        .residents
        .list_residents()
        .map_err(|error| error.to_string())?
    {
        let sources = core
            .residents
            .list_sources(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?;
        if sources
            .iter()
            .any(|source| source.kind == ResidentSourceKind::Api && source.enabled)
        {
            dependents.push(record.chat_id);
        }
    }
    Ok(dependents)
}

/// Starts or stops the listener as the wanted set requires.
///
/// The registry handle is cloned out of the runtime first, so binding, stopping
/// and joining a listener never happen while the runtime lock is held.
fn sync_listener(runtime: &Arc<Mutex<DesktopRuntime>>, wanted: bool) -> Result<(), String> {
    let registry = {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        core.http.clone()
    };
    match registry.plan(wanted) {
        Plan::Idle => Ok(()),
        Plan::Stop(server) => {
            // Dropped outside the runtime lock: joining the accept thread must
            // never wait on a route that is itself waiting for that lock.
            let address = server.display_address();
            drop(server);
            eprintln!("aworkit: Resident API stopped listening on {address}");
            Ok(())
        }
        Plan::Start(port) => {
            registry.note_bind_attempt();
            let server = match server::start(Arc::downgrade(runtime), port) {
                Ok(server) => server,
                Err(detail) => {
                    // One attempt per user action: the latch keeps every later
                    // tick from retrying an occupied port.
                    registry.mark_bind_blocked();
                    return Err(detail);
                }
            };
            let address = server.display_address();
            registry.install(server);
            eprintln!("aworkit: Resident API listening on http://{address}");
            Ok(())
        }
    }
}

/// Whether a failed API listener pauses a Resident in this state.
///
/// Only dispatch can be suspended, so only an idle or running Resident is
/// paused. A paused Resident keeps the pause reason the operator can see, and a
/// completed Resident stays terminal.
fn pauses_on_api_failure(state: ResidentState) -> bool {
    matches!(state, ResidentState::Idle | ResidentState::Running)
}

/// Pauses every Resident that owns an enabled `api` source after a bind failure.
///
/// A Resident that is already paused or completed keeps its state: the failure
/// of a listener it no longer depends on must not rewrite its pause reason.
fn pause_dependents(runtime: &Arc<Mutex<DesktopRuntime>>, chat_ids: &[String], detail: &str) {
    let detail = truncate(detail, MAX_PAUSE_DETAIL_BYTES);
    for chat_id in chat_ids {
        let now = now_epoch_ms();
        let record = {
            let core = match runtime.lock() {
                Ok(core) => core,
                Err(_) => {
                    eprintln!(
                        "aworkit: cannot pause Resident '{chat_id}': runtime lock unavailable"
                    );
                    return;
                }
            };
            let current = match core.residents.load_resident(chat_id, RESIDENT_BRANCH_ID) {
                Ok(Some(record)) => record,
                _ => continue,
            };
            if !pauses_on_api_failure(current.state) {
                continue;
            }
            match core.residents.set_resident_state(
                chat_id,
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(PauseReason::Dependency),
                Some(&detail),
                now,
            ) {
                Ok(record) => record,
                Err(error) => {
                    eprintln!(
                        "aworkit: could not pause Resident '{chat_id}' on an API failure: {error}"
                    );
                    continue;
                }
            }
        };
        let command_id = format!(
            "resident.api-error.{}",
            &digest_bytes(format!("aworkit-resident-api-error-v1:{chat_id}:{now}").as_bytes())
                [..40]
        );
        let fact = (
            "chat.resident-state-changed",
            json!({
                "residentId": record.chat_id,
                "state": "paused",
                "reason": "dependency",
                "detail": detail,
                "cause": "api_bind_failed",
                "passCancelled": false,
                "createdAt": now_label(),
            }),
        );
        if let Err(error) = pass::append_facts(runtime, chat_id, &command_id, vec![fact]) {
            eprintln!("aworkit: could not record a Resident API failure: {error}");
        }
    }
}

/// Truncates `text` to at most `limit` bytes on a character boundary.
fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

//! Out-of-band cancellation keyed by Chat. The controller lives outside the
//! desktop coordinator and each Chat worker so a
//! Stop command never waits behind the work it is meant to interrupt.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use aworkit_capability_host::CancellationToken;

pub(crate) type JobStopper = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Default)]
pub struct WorkflowCancellationController {
    state: Arc<Mutex<CancellationState>>,
}

#[derive(Default)]
struct CancellationState {
    stop_jobs: Option<JobStopper>,
    active: BTreeMap<String, ActiveWorkflow>,
    pending: BTreeMap<String, PendingStopRequestV1>,
    requested: BTreeMap<String, StopRequestV1>,
    /// The pass currently expected to register for this Chat.
    ///
    /// A Resident binds its queued item here before it dispatches, so a Stop
    /// that arrives before the pipeline registers can name the pass it targets
    /// instead of cancelling whichever pass registers next. An ordinary Chat
    /// pass has no binding.
    pass_bindings: BTreeMap<String, String>,
}

struct PendingStopRequestV1 {
    command_id: String,
    chat_id: String,
    /// The pass this Stop was requested for. `None` keeps the ordinary Chat
    /// meaning: cancel the pass that registers next.
    pass_id: Option<String>,
}

struct ActiveWorkflow {
    chat_id: String,
    run_id: String,
    cancellation: CancellationToken,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StopRequestV1 {
    pub(crate) command_id: String,
    pub(crate) chat_id: String,
    pub(crate) run_id: String,
}

pub(crate) struct ActiveWorkflowGuard {
    controller: WorkflowCancellationController,
    chat_id: String,
    run_id: String,
}

/// Marks one Resident pass as the pass a Chat's pending Stop targets.
///
/// Dropping it removes the binding, so a Stop for the settled pass can never
/// be consumed by the pass that follows.
pub(crate) struct ResidentPassBinding {
    controller: WorkflowCancellationController,
    chat_id: String,
    pass_id: String,
}

impl WorkflowCancellationController {
    /// Job control remains available while a model pass is suspended for approval.
    pub(crate) fn set_job_stopper(&self, stop: JobStopper) {
        if let Ok(mut state) = self.state.lock() {
            state.stop_jobs = Some(stop);
        }
    }
    pub(crate) fn register(
        &self,
        chat_id: &str,
        run_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ActiveWorkflowGuard, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "workflow cancellation state is unavailable".to_owned())?;
        if state.active.contains_key(chat_id) {
            return Err("this Chat already has a workflow registered for cancellation".into());
        }
        state.active.insert(
            chat_id.to_owned(),
            ActiveWorkflow {
                chat_id: chat_id.to_owned(),
                run_id: run_id.to_owned(),
                cancellation: cancellation.clone(),
            },
        );
        if let Some(request) = state.pending.remove(chat_id) {
            // A Stop names the pass it was requested for. A marker whose pass
            // is no longer the bound pass belongs to settled work: consuming it
            // here would cancel a pass nobody asked to stop.
            let targets_this_pass = match request.pass_id.as_deref() {
                None => true,
                Some(target) => state
                    .pass_bindings
                    .get(chat_id)
                    .is_some_and(|bound| bound == target),
            };
            if targets_this_pass {
                cancellation.cancel();
                state.requested.insert(
                    run_id.to_owned(),
                    StopRequestV1 {
                        command_id: request.command_id,
                        chat_id: request.chat_id,
                        run_id: run_id.to_owned(),
                    },
                );
            }
        }
        Ok(ActiveWorkflowGuard {
            controller: self.clone(),
            chat_id: chat_id.to_owned(),
            run_id: run_id.to_owned(),
        })
    }

    /// Binds the pass a Resident is about to dispatch.
    ///
    /// The pass driver holds the returned value for exactly one pass, so the
    /// binding (and with it any unconsumed targeted Stop) cannot outlive it.
    pub(crate) fn bind_pass(
        &self,
        chat_id: &str,
        pass_id: &str,
    ) -> Result<ResidentPassBinding, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "workflow cancellation state is unavailable".to_owned())?;
        if let Some(bound) = state.pass_bindings.get(chat_id)
            && bound != pass_id
        {
            return Err(format!(
                "this Chat already has a bound Resident pass '{bound}'"
            ));
        }
        state
            .pass_bindings
            .insert(chat_id.to_owned(), pass_id.to_owned());
        Ok(ResidentPassBinding {
            controller: self.clone(),
            chat_id: chat_id.to_owned(),
            pass_id: pass_id.to_owned(),
        })
    }

    /// Requests cancellation for one named pass.
    ///
    /// When no pipeline has registered yet the request is queued with its pass
    /// identity, so registration can tell it apart from a request aimed at a
    /// different pass.
    pub(crate) fn request_stop_for_pass(
        &self,
        chat_id: &str,
        command_id: &str,
        pass_id: &str,
    ) -> Result<bool, String> {
        let (active, stop_jobs) = self.signal_stop(chat_id, command_id, Some(pass_id))?;
        if let Some(stop) = stop_jobs {
            stop(chat_id);
        }
        Ok(active)
    }

    /// Requests cancellation only when the UI targets the exact active Chat.
    /// `false` means no workflow was active; suspended approvals are settled by
    /// the normal runtime command after it acquires the mutex.
    pub fn request_stop(&self, chat_id: &str, command_id: &str) -> Result<bool, String> {
        let (active, stop_jobs) = self.signal_stop(chat_id, command_id, None)?;
        if let Some(stop) = stop_jobs {
            stop(chat_id);
        }
        Ok(active)
    }

    /// Signal the live pass before entering the job registry, with no
    /// cancellation-controller lock held during process cleanup.
    fn signal_stop(
        &self,
        chat_id: &str,
        command_id: &str,
        pass_id: Option<&str>,
    ) -> Result<(bool, Option<JobStopper>), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "workflow cancellation state is unavailable".to_owned())?;
        let stop_jobs = state.stop_jobs.clone();
        let Some(active) = state.active.get(chat_id) else {
            if let Some(pending) = state.pending.get(chat_id) {
                return if pending.command_id == command_id && pending.chat_id == chat_id {
                    Ok((false, stop_jobs))
                } else {
                    Err("another Stop request is already pending".into())
                };
            }
            // The run span is committed immediately before pipeline dispatch.
            // Queue this exact target across that narrow registration window;
            // the Tauri command removes it again if normal command validation
            // later proves that no workflow was running.
            state.pending.insert(
                chat_id.to_owned(),
                PendingStopRequestV1 {
                    command_id: command_id.to_owned(),
                    chat_id: chat_id.to_owned(),
                    pass_id: pass_id.map(str::to_owned),
                },
            );
            return Ok((false, stop_jobs));
        };
        let request = StopRequestV1 {
            command_id: command_id.to_owned(),
            chat_id: active.chat_id.clone(),
            run_id: active.run_id.clone(),
        };
        active.cancellation.cancel();
        let run_id = active.run_id.clone();
        state.requested.entry(run_id).or_insert(request);
        Ok((true, stop_jobs))
    }

    /// Removes every unclaimed Stop marker for a Chat.
    ///
    /// Called when a Resident pass settles: whatever it left unclaimed was
    /// aimed at that pass and must not cancel the next one. A request a live
    /// pass already claimed lives under its Run identity and is untouched.
    pub(crate) fn clear_pending_stops(&self, chat_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(chat_id);
        }
    }

    /// Removes an unclaimed early request after the ordinary Stop command has
    /// settled or failed validation. Requests already claimed by a run are
    /// consumed by `take_request` and are unaffected.
    pub fn discard_request(&self, command_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state
                .pending
                .retain(|_, request| request.command_id != command_id);
            state
                .requested
                .retain(|_, request| request.command_id != command_id);
        }
    }

    /// Removes a stop marker that belongs to no live pass.
    ///
    /// A Resident Stop is signalled from a command that already holds the
    /// runtime lock, so it can return before the pass settles. When the durable
    /// Resident state shows that no pass is running, neither the early pending
    /// request nor an unclaimed requested entry may survive: either would
    /// cancel the Resident's next pass. A request that a live pass has already
    /// claimed is consumed by `take_request` and is left untouched here.
    pub fn discard_stop_request(&self, chat_id: &str, command_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .pending
                .get(chat_id)
                .is_some_and(|request| request.command_id == command_id)
            {
                state.pending.remove(chat_id);
            }
            state.requested.retain(|_, request| {
                !(request.chat_id == chat_id && request.command_id == command_id)
            });
        }
    }

    pub(crate) fn take_request(&self, chat_id: &str, run_id: &str) -> Option<StopRequestV1> {
        self.state
            .lock()
            .ok()
            .and_then(|mut state| state.requested.remove(run_id))
            .filter(|request| request.chat_id == chat_id)
    }

    fn unregister(&self, chat_id: &str, run_id: &str) {
        if let Ok(mut state) = self.state.lock()
            && state
                .active
                .get(chat_id)
                .is_some_and(|active| active.chat_id == chat_id && active.run_id == run_id)
        {
            state.active.remove(chat_id);
        }
    }
}

impl Drop for ActiveWorkflowGuard {
    fn drop(&mut self) {
        self.controller.unregister(&self.chat_id, &self.run_id);
    }
}

impl Drop for ResidentPassBinding {
    fn drop(&mut self) {
        if let Ok(mut state) = self.controller.state.lock()
            && state
                .pass_bindings
                .get(&self.chat_id)
                .is_some_and(|bound| bound == &self.pass_id)
        {
            state.pass_bindings.remove(&self.chat_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_is_scoped_to_the_exact_active_chat_and_consumed_once() {
        let controller = WorkflowCancellationController::default();
        let cancellation = CancellationToken::default();
        let guard = controller
            .register("chat.active", "run.active", cancellation.clone())
            .expect("register");

        assert!(
            !controller
                .request_stop("chat.other", "chat.other-stop")
                .unwrap()
        );
        assert!(!cancellation.is_cancelled());
        controller.discard_request("chat.other-stop");
        assert!(
            controller
                .request_stop("chat.active", "chat.stop")
                .expect("stop")
        );
        assert!(cancellation.is_cancelled());
        assert_eq!(
            controller
                .take_request("chat.active", "run.active")
                .expect("request")
                .command_id,
            "chat.stop"
        );
        assert!(
            controller
                .take_request("chat.active", "run.active")
                .is_none()
        );
        drop(guard);
        assert!(
            !controller
                .request_stop("chat.active", "chat.stop-again")
                .expect("idle")
        );
        controller.discard_request("chat.stop-again");
    }

    #[test]
    fn stop_queued_just_before_registration_cancels_that_exact_chat() {
        let controller = WorkflowCancellationController::default();
        assert!(
            !controller
                .request_stop("chat.active", "chat.stop-early")
                .expect("queue early stop")
        );
        let cancellation = CancellationToken::default();
        let _guard = controller
            .register("chat.active", "run.active", cancellation.clone())
            .expect("register");

        assert!(cancellation.is_cancelled());
        assert_eq!(
            controller
                .take_request("chat.active", "run.active")
                .expect("claimed request")
                .command_id,
            "chat.stop-early"
        );
    }

    #[test]
    fn two_chats_run_and_stop_independently() {
        let controller = WorkflowCancellationController::default();
        let a = CancellationToken::default();
        let b = CancellationToken::default();
        let ga = controller.register("chat.a", "run.a", a.clone()).unwrap();
        let _gb = controller.register("chat.b", "run.b", b.clone()).unwrap();
        assert!(
            controller
                .register("chat.a", "run.a", CancellationToken::default())
                .is_err()
        );
        assert!(controller.request_stop("chat.a", "stop.a").unwrap());
        assert!(a.is_cancelled());
        assert!(!b.is_cancelled());
        drop(ga);
        assert!(controller.request_stop("chat.b", "stop.b").unwrap());
        assert!(b.is_cancelled());
        assert_eq!(
            controller
                .take_request("chat.a", "run.a")
                .unwrap()
                .command_id,
            "stop.a"
        );
        assert_eq!(
            controller
                .take_request("chat.b", "run.b")
                .unwrap()
                .command_id,
            "stop.b"
        );
    }

    #[test]
    fn stop_reaches_jobs_while_workflow_is_suspended() {
        let controller = WorkflowCancellationController::default();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let sink = observed.clone();
        controller.set_job_stopper(Arc::new(move |owner| {
            sink.lock().unwrap().push(owner.to_owned())
        }));
        assert!(
            !controller
                .request_stop("chat.suspended", "stop.suspended")
                .unwrap()
        );
        assert_eq!(*observed.lock().unwrap(), ["chat.suspended"]);
    }

    /// A Resident Stop names the pass it was requested for. When the pass
    /// settles before its pipeline registers, the leftover marker must not
    /// cancel the next pass of the same Resident.
    #[test]
    fn a_stop_for_a_settled_resident_pass_never_cancels_the_next_pass() {
        let controller = WorkflowCancellationController::default();
        let first = controller.bind_pass("chat.resident", "pass.1").unwrap();
        assert!(
            !controller
                .request_stop_for_pass("chat.resident", "stop.1", "pass.1")
                .expect("queue the targeted stop")
        );
        // The pass settled before the pipeline could register.
        drop(first);
        controller.clear_pending_stops("chat.resident");

        let _second = controller.bind_pass("chat.resident", "pass.2").unwrap();
        let cancellation = CancellationToken::default();
        let _active = controller
            .register("chat.resident", "run.2", cancellation.clone())
            .expect("register the next pass");
        assert!(
            !cancellation.is_cancelled(),
            "a Stop aimed at the settled pass must not cancel the next one"
        );
    }

    /// Even without the settlement cleanup, registration compares the marker's
    /// pass identity with the bound pass and discards a stale one.
    #[test]
    fn registration_discards_a_marker_whose_pass_is_no_longer_bound() {
        let controller = WorkflowCancellationController::default();
        let first = controller.bind_pass("chat.resident", "pass.1").unwrap();
        controller
            .request_stop_for_pass("chat.resident", "stop.1", "pass.1")
            .expect("queue the targeted stop");
        drop(first);
        let _second = controller.bind_pass("chat.resident", "pass.2").unwrap();
        let cancellation = CancellationToken::default();
        let _active = controller
            .register("chat.resident", "run.2", cancellation.clone())
            .expect("register the next pass");
        assert!(!cancellation.is_cancelled());
    }

    /// A Stop for the pass that actually registers still cancels it.
    #[test]
    fn a_stop_bound_to_the_registering_pass_cancels_it() {
        let controller = WorkflowCancellationController::default();
        let _binding = controller.bind_pass("chat.resident", "pass.1").unwrap();
        assert!(
            !controller
                .request_stop_for_pass("chat.resident", "stop.1", "pass.1")
                .expect("queue the targeted stop")
        );
        let cancellation = CancellationToken::default();
        let _active = controller
            .register("chat.resident", "run.1", cancellation.clone())
            .expect("register");
        assert!(cancellation.is_cancelled());
        assert_eq!(
            controller
                .take_request("chat.resident", "run.1")
                .expect("claimed")
                .command_id,
            "stop.1"
        );
    }
}

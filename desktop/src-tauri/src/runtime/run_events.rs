//! Span-aware producers for the canonical semantic Chat event stream.
//!
//! This module owns no sequence and no presentation callback. Every producer
//! submits a semantic draft through the injected committer; only the exact
//! durably committed envelope is retained for execution bookkeeping.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use aworkit_capability_host::{
    CancellationToken, ModelEventObserverV1, ModelEventV1, ModelToolEventV1,
};
use serde_json::{Value, json};

use super::{
    graph_pass::GraphNodeActivityV1,
    semantic_events::{CoreEventEnvelope, SemanticEventCommitter, SemanticEventDraft},
};

#[derive(Default)]
struct RunEventState {
    prepared_text_context: Option<(Value, Value)>,
    events: Vec<CoreEventEnvelope>,
    started_spans: BTreeSet<String>,
    terminal_spans: BTreeSet<String>,
    parent_spans: BTreeMap<String, String>,
    active_model_node: Option<String>,
    active_tool_node: Option<String>,
    agent_loop_span: Option<String>,
    active_subagent_span: Option<String>,
    tool_requests: BTreeMap<String, String>,
    commit_error: Option<String>,
    /// Last compaction advisory published for this stream. A condition that
    /// persists is reported once instead of on every turn, and a cleared
    /// condition re-arms the next report.
    last_compaction_advisory: Option<String>,
}

/// One streamed provider chunk used to mean one durable commit, which placed the
/// client's per-chunk cost in front of the provider stream: the visible stream
/// rate decayed with the size of the Chat because every chunk re-validated and
/// re-read the whole history. Consecutive text for the same span and channel is
/// merged into one event per window instead.
const DELTA_EVENT_KIND: &str = "span.content_delta";
/// Longest a streamed fragment waits before it is committed as one event.
const DELTA_COALESCE_WINDOW: Duration = Duration::from_millis(60);
/// Upper bound on one merged delta so a single event stays small.
const DELTA_COALESCE_MAX_BYTES: usize = 8 * 1024;

/// Streamed text accumulated for the next durable delta commit.
struct PendingDelta {
    draft: SemanticEventDraft,
    started: Instant,
}

/// Serializes all semantic proposals for one command execution.
pub(crate) struct RunEventStream {
    request_id: String,
    run_id: String,
    committer: Arc<dyn SemanticEventCommitter>,
    cancellation: CancellationToken,
    publish_lock: Mutex<()>,
    state: Mutex<RunEventState>,
    pending_delta: Mutex<Option<PendingDelta>>,
    /// Latest delegating-Agent conversation prefix. A forked child projects a
    /// bounded prefix from this snapshot, so the same fork is reproducible.
    parent_conversation: Mutex<Option<ParentConversationV1>>,
    /// Set only on a detached background-child stream, so its span root can be
    /// attributed to the delegated scope rather than to the parent Agent.
    subagent_child: Option<String>,
    /// When this stream last committed an event, in epoch seconds. A pass that
    /// commits nothing is silent, not necessarily working, so the stall monitor
    /// reads this to make silence visible.
    last_commit_epoch_seconds: std::sync::atomic::AtomicU64,
}

/// How long a live pass may commit nothing before its silence is reported.
/// A long provider turn still streams and commits, so this is not a deadline: it
/// is the point at which "no events" stops being explainable.
pub(crate) const PASS_STALL_AFTER_SECONDS: u64 = 180;
/// How often a continued stall is re-reported, so a hung pass keeps leaving a
/// trail instead of one stale line.
const PASS_STALL_REPEAT_SECONDS: u64 = 300;
/// Poll interval of the monitor. Short enough that dropping the monitor stops it
/// promptly, long enough to cost nothing while a pass runs.
const PASS_STALL_POLL_MILLIS: u64 = 250;

/// Watches one pass for silence and reports it. Dropping the monitor stops and
/// joins the watcher, so no thread outlives the pass it watches.
pub(crate) struct PassStallMonitorV1 {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PassStallMonitorV1 {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Decide whether a pass that last committed at `last_commit` is due a stall
/// report at `now`. Pure so the threshold and the repeat window are testable
/// without waiting on a clock.
fn stall_report_seconds(
    now: u64,
    last_commit: u64,
    last_reported: Option<u64>,
    after_seconds: u64,
    repeat_seconds: u64,
) -> Option<u64> {
    let age = now.saturating_sub(last_commit);
    if age < after_seconds {
        return None;
    }
    if let Some(last_reported) = last_reported
        && now.saturating_sub(last_reported) < repeat_seconds
    {
        return None;
    }
    Some(age)
}

/// Report one stall if it is due, returning the moment it was reported.
///
/// Kept separate from the watcher thread so the durable report can be asserted
/// without waiting for a real stall window.
fn report_stall_if_due(
    stream: &RunEventStream,
    now: u64,
    last_reported: Option<u64>,
    after_seconds: u64,
    repeat_seconds: u64,
) -> Option<u64> {
    let last_commit = stream
        .last_commit_epoch_seconds
        .load(std::sync::atomic::Ordering::Relaxed);
    let age = stall_report_seconds(
        now,
        last_commit,
        last_reported,
        after_seconds,
        repeat_seconds,
    )?;
    let sequence = stream.committed_sequence();
    // Reporting is durable evidence: if it cannot be committed the stream is
    // already unhealthy and says so on its own.
    let _ = stream.context_event(
        "chat.stall",
        json!({
            "status": "stalled",
            "ageSeconds": age,
            "lastCommittedSequence": sequence,
            "observedAt": now.to_string(),
            "body": format!(
                "This pass has committed no event for {age}s. The last committed sequence is \
                 {sequence}; it is still running, so its status is stalled rather than running."
            ),
        }),
    );
    Some(now)
}

fn epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_secs())
}

/// The conversation prefix the delegating Agent had committed when its tools
/// became callable in the current model turn.
#[derive(Clone)]
pub(crate) struct ParentConversationV1 {
    pub input: Value,
    pub exchanges: Vec<aworkit_capability_host::ModelToolExchangeV1>,
}

impl RunEventStream {
    pub(crate) fn active_context_node(&self) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .active_model_node
            .as_ref()
            .and_then(|id| {
                state
                    .events
                    .iter()
                    .find(|e| e.kind == "span.started" && e.span_id.as_ref() == Some(id))
            })
            .and_then(|e| e.payload["nodeId"].as_str())
            .map(str::to_owned)
    }
    /// Shared view of the committed stream for the read-only scans a model turn
    /// performs several times; a durable committer serves all of them from one
    /// decoded snapshot instead of a fresh history read per caller.
    pub(crate) fn context_events_shared(
        &self,
    ) -> Result<super::semantic_events::SharedEvents, String> {
        self.committer.committed_events_shared()
    }
    /// Durable status for unavailable capabilities, shared by normal execution
    /// and approval recovery so both native paths expose the same warning.
    ///
    /// A standing condition is worth saying once per Chat, not once per pass:
    /// the recorded Chat re-emitted six identical warnings on seven requests.
    /// The active condition set is derived from committed evidence, so the
    /// deduplication survives the fresh `RunEventStream` each pass and a
    /// distinct warning never re-arms another by alternating. A warning the
    /// current pass no longer reports is committed as cleared, so a condition
    /// that later returns notifies again instead of staying muted.
    pub(crate) fn capability_warnings(&self, workflow: &Value) -> Result<(), String> {
        let current: BTreeSet<String> = workflow
            .get("capabilityWarnings")
            .and_then(Value::as_array)
            .map(|warnings| {
                warnings
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut active: BTreeSet<String> = BTreeSet::new();
        for event in self.committer.committed_events_shared()?.iter() {
            match event.kind.as_str() {
                "workflow.capability-warning" => {
                    if let Some(message) = event.payload["message"].as_str() {
                        active.insert(message.to_owned());
                    }
                }
                "workflow.capability-warning-cleared" => {
                    if let Some(message) = event.payload["message"].as_str() {
                        active.remove(message);
                    }
                }
                _ => {}
            }
        }
        let mut drafts: Vec<(&str, Value)> = Vec::new();
        for message in current.difference(&active) {
            drafts.push((
                "workflow.capability-warning",
                json!({"message": message, "status": "warning"}),
            ));
        }
        for message in active.difference(&current) {
            drafts.push((
                "workflow.capability-warning-cleared",
                json!({"message": message}),
            ));
        }
        if !drafts.is_empty() {
            self.context_batch(drafts)?;
        }
        Ok(())
    }

    pub(crate) fn context_event(
        &self,
        kind: &str,
        mut payload: Value,
    ) -> Result<CoreEventEnvelope, String> {
        payload["requestId"] = json!(self.request_id);
        payload["runId"] = json!(self.run_id);
        payload["createdAt"] = json!(now_label());
        self.publish(SemanticEventDraft::new(kind, payload))
            .ok_or_else(|| {
                self.ensure_healthy()
                    .err()
                    .unwrap_or_else(|| "Context event was not committed".into())
            })
    }
    /// Publishes a compaction advisory once per condition.
    ///
    /// A persistent condition (a window too small for the target, a missing
    /// window) is worth saying once, not on every turn: the recorded 32k run
    /// emitted 47 identical warnings. `None` clears the condition so a later
    /// recurrence is reported again.
    pub(crate) fn context_advisory_once(
        &self,
        advisory: Option<&str>,
        mut payload: Value,
    ) -> Result<(), String> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match advisory {
                None => {
                    state.last_compaction_advisory = None;
                    return Ok(());
                }
                Some(body) if state.last_compaction_advisory.as_deref() == Some(body) => {
                    return Ok(());
                }
                Some(body) => state.last_compaction_advisory = Some(body.to_owned()),
            }
        }
        payload["body"] = json!(advisory);
        self.context_event("context.compaction-warning", payload)
            .map(|_| ())
    }

    pub(crate) fn context_batch(&self, entries: Vec<(&str, Value)>) -> Result<(), String> {
        let _publish = self.publish_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_healthy()?;
        let drafts = entries
            .into_iter()
            .map(|(kind, mut payload)| {
                payload["requestId"] = json!(self.request_id);
                payload["runId"] = json!(self.run_id);
                payload["createdAt"] = json!(now_label());
                SemanticEventDraft::new(kind, payload)
            })
            .collect();
        match self.committer.commit(drafts) {
            Ok(events) => {
                self.state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .events
                    .extend(events);
                Ok(())
            }
            Err(error) => {
                self.cancellation.cancel();
                self.state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .commit_error = Some(error.clone());
                Err(error)
            }
        }
    }
    pub(crate) fn record_text_context(
        &self,
        input: &Value,
        context: &aworkit_capability_host::ModelToolRequestV1,
    ) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepared_text_context = serde_json::to_value(context)
            .ok()
            .map(|document| (input.clone(), document));
    }
    /// Stable selection generation; replacement never rewrites prior requests.
    pub(crate) fn instruction_context_revision_for(
        &self,
        node: &str,
        child: Option<&str>,
    ) -> Result<String, String> {
        Ok(self
            .committer
            .committed_events_shared()?
            .iter()
            .rev()
            .find(|e| {
                matches!(e.kind.as_str(), "context.edited" | "context.compacted")
                    && e.payload["nodeId"] == node
                    && e.payload["child"].as_str() == child
            })
            .map_or_else(|| "ordinary".into(), |e| format!("edit:{}", e.sequence)))
    }

    pub(crate) fn publish_instruction_context(
        &self,
        node: &str,
        event: &Value,
        diagnostics: &[String],
    ) -> Result<(), String> {
        let mut metadata = event.clone();
        if let Some(object) = metadata.as_object_mut() {
            object.remove("text");
        }
        self.publish(SemanticEventDraft::new(
            "context.instructions",
            json!({
                "requestId":self.request_id, "runId":self.run_id, "nodeId":node,
                "event":metadata, "diagnostics":diagnostics,
            }),
        ))
        .ok_or_else(|| "instruction context diagnostics could not be committed".to_owned())?;
        Ok(())
    }
    /// Resolve user context revisions through durable history at the core boundary.
    /// Subagents own separate temporary contexts and never inherit a parent edit.
    pub(crate) fn revise_model_context(
        &self,
        request: &mut aworkit_capability_host::ModelToolRequestV1,
    ) -> Result<(), String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .active_subagent_span
            .as_ref()
            .is_some_and(|id| !state.terminal_spans.contains(id))
        {
            return Ok(());
        }
        let node_id = state
            .active_model_node
            .as_ref()
            .and_then(|id| {
                state.events.iter().find(|event| {
                    event.kind == "span.started" && event.span_id.as_ref() == Some(id)
                })
            })
            .and_then(|event| event.payload["nodeId"].as_str())
            .map(str::to_owned);
        drop(state);
        if let Some(node_id) = node_id {
            let events = self.committer.committed_events_shared()?;
            let Some(mut edit) = super::context_inspection::saved_edit(&events, &node_id)? else {
                return Ok(());
            };
            // A saved revision supplies history; this pass supplies the tool
            // interface, so the current definitions are adopted. A revision whose
            // recorded calls name a capability this pass no longer selects is
            // declined rather than allowed to end the call.
            if let super::context_inspection::ContextAdmissionV1::Unavailable(capabilities) =
                super::context_inspection::admit_edit(&mut edit, &request.tools)
            {
                self.publish(SemanticEventDraft::new(
                    "context.selection-declined",
                    json!({
                        "requestId": self.request_id,
                        "runId": self.run_id,
                        "nodeId": node_id,
                        "source": "edit",
                        "capabilities": capabilities,
                        "body": format!(
                            "A saved context revision was not applied: it calls {} that this pass does not select. Committed evidence is unchanged.",
                            capabilities.join(", ")
                        ),
                    }),
                ));
                return Ok(());
            }
            super::context_inspection::apply_edit(&events, &edit, request)?;
        }
        Ok(())
    }

    /// Review rationale and usage are separate from assistant messages/reasoning.
    pub(crate) fn publish_approval_review(
        &self,
        call: &aworkit_capability_host::ModelToolCallV1,
        review: &super::approvals::reviewer::ReviewDecision,
    ) {
        self.publish(SemanticEventDraft::new(
            "approval.reviewed",
            json!({
                "requestId":self.request_id,"runId":self.run_id,"createdAt":now_label(),
                "callId":call.call_id,"capabilityId":call.capability_id,
                "decision":review.decision,"reason":review.reason,
                "inputTokens":review.input_tokens,"outputTokens":review.output_tokens,
                "cache":review.cache,
            }),
        ));
    }

    pub(crate) fn publish_filesystem_permission(
        &self,
        call: &aworkit_capability_host::ModelToolCallV1,
        grant: &super::approvals::FilesystemGrant,
    ) {
        self.publish(SemanticEventDraft::new(
            "approval.permission_used",
            json!({
                "requestId":self.request_id,"runId":self.run_id,"createdAt":now_label(),
                "callId":call.call_id,"capabilityId":call.capability_id,"permission":grant,
            }),
        ));
    }
    pub(crate) fn new(
        request_id: String,
        run_id: String,
        committer: Arc<dyn SemanticEventCommitter>,
        cancellation: CancellationToken,
    ) -> Self {
        Self::create(request_id, run_id, committer, cancellation, None)
    }

    /// Shared constructor. `subagent_child` marks a detached background-child
    /// stream so its evidence root is attributed to the delegated scope.
    fn create(
        request_id: String,
        run_id: String,
        committer: Arc<dyn SemanticEventCommitter>,
        cancellation: CancellationToken,
        subagent_child: Option<String>,
    ) -> Self {
        let state = match committer.committed_events_shared() {
            Ok(events) => rehydrate_state(&request_id, &run_id, &events),
            Err(error) => RunEventState {
                commit_error: Some(error),
                ..RunEventState::default()
            },
        };
        let stream = Self {
            request_id,
            run_id,
            committer,
            cancellation,
            publish_lock: Mutex::new(()),
            state: Mutex::new(state),
            pending_delta: Mutex::new(None),
            parent_conversation: Mutex::new(None),
            subagent_child,
            last_commit_epoch_seconds: std::sync::atomic::AtomicU64::new(epoch_seconds()),
        };
        stream.ensure_root_span();
        stream
    }

    /// Watches this pass for silence until the returned monitor is dropped.
    ///
    /// A pass that commits nothing for [`PASS_STALL_AFTER_SECONDS`] is reported
    /// as `chat.stall` with the last committed sequence and its age, so a hung
    /// Run cannot sit open with zero events until the user stops it. Reporting
    /// never ends the pass: only the model's answer, the user or an authority
    /// denial may.
    pub(crate) fn start_stall_monitor(self: &Arc<Self>) -> PassStallMonitorV1 {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = Arc::clone(self);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("aworkit-pass-stall".into())
            .spawn(move || {
                let mut last_reported: Option<u64> = None;
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(PASS_STALL_POLL_MILLIS));
                    if thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let now = epoch_seconds();
                    let Some(reported) = report_stall_if_due(
                        &stream,
                        now,
                        last_reported,
                        PASS_STALL_AFTER_SECONDS,
                        PASS_STALL_REPEAT_SECONDS,
                    ) else {
                        continue;
                    };
                    last_reported = Some(reported);
                }
            });
        PassStallMonitorV1 {
            stop,
            thread: thread.ok(),
        }
    }

    /// Position of the newest committed event in this stream, which is what a
    /// stall report names.
    pub(crate) fn committed_sequence(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .events
            .len()
    }

    /// Captures the delegating Agent's conversation prefix for this model turn.
    /// Only the top-level Agent authority calls this: delegated children leave
    /// their parent's snapshot untouched.
    pub(crate) fn record_parent_turn(
        &self,
        input: &Value,
        exchanges: &[aworkit_capability_host::ModelToolExchangeV1],
    ) {
        *self
            .parent_conversation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(ParentConversationV1 {
            input: input.clone(),
            exchanges: exchanges.to_vec(),
        });
    }

    /// Latest captured delegating-Agent conversation prefix, if any.
    pub(crate) fn parent_conversation(&self) -> Option<ParentConversationV1> {
        self.parent_conversation
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn belongs_to(&self, request_id: &str, run_id: &str) -> bool {
        self.request_id == request_id && self.run_id == run_id
    }

    /// Creates an independent evidence stream for one background child. The
    /// child keeps its own span root so its committed activity can outlive the
    /// delegating pass: a parent span may never terminate while a committed
    /// child span is still open. The child still commits to the same Run
    /// history, and its frame records the lineage back to the delegating tool.
    pub(crate) fn detached_child(&self, child_request_id: String, child_id: String) -> Arc<Self> {
        Arc::new(Self::create(
            child_request_id,
            self.run_id.clone(),
            self.committer.clone(),
            self.cancellation.clone(),
            Some(child_id),
        ))
    }

    fn run_span_id(&self) -> String {
        format!("span.run.{}.{}", self.run_id, self.request_id)
    }

    fn ensure_root_span(&self) {
        self.start_span(
            self.run_span_id(),
            None,
            "run",
            "run",
            "Run".to_owned(),
            None,
            self.subagent_child
                .as_ref()
                .map_or(Value::Null, |child| json!({"subagentChildId": child})),
        );
    }

    fn publish(&self, mut draft: SemanticEventDraft) -> Option<CoreEventEnvelope> {
        // Every fact a delegated child commits carries its durable child
        // identity, so the desktop can render one child's exact evidence from
        // the same canonical history without a second event source.
        if let Some(child) = &self.subagent_child {
            if draft.payload.get("subagentChildId").is_none() {
                draft.payload["subagentChildId"] = json!(child);
            }
        }
        let _publish = self
            .publish_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .commit_error
            .is_some()
        {
            return None;
        }
        if draft.kind == DELTA_EVENT_KIND {
            return self.publish_delta(draft);
        }
        // Any other event is an ordering boundary: the text that arrived before it
        // must be durable first, so a settled span never follows its own output.
        self.flush_pending_delta();
        self.commit_draft(draft)
    }

    /// Merges streamed text into at most one event per window.
    fn publish_delta(&self, draft: SemanticEventDraft) -> Option<CoreEventEnvelope> {
        let mut pending = self
            .pending_delta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(current) = pending.as_mut() {
            let mergeable = same_delta_target(&current.draft, &draft)
                && current.started.elapsed() < DELTA_COALESCE_WINDOW
                && delta_text_len(&current.draft.payload) < DELTA_COALESCE_MAX_BYTES;
            if mergeable {
                append_delta_text(&mut current.draft.payload, &draft.payload);
                if delta_text_len(&current.draft.payload) < DELTA_COALESCE_MAX_BYTES
                    && current.started.elapsed() < DELTA_COALESCE_WINDOW
                {
                    return None;
                }
            }
        }
        let ready = pending.take();
        drop(pending);
        if let Some(ready) = ready {
            let committed = self.commit_draft(ready.draft);
            if committed.is_none() && self.ensure_healthy().is_err() {
                return None;
            }
        }
        // Start the next window; a chunk larger than the bound is committed alone.
        if delta_text_len(&draft.payload) >= DELTA_COALESCE_MAX_BYTES {
            return self.commit_draft(draft);
        }
        *self
            .pending_delta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(PendingDelta {
            draft,
            started: Instant::now(),
        });
        None
    }

    /// Commits text that is still waiting for its window.
    fn flush_pending_delta(&self) {
        let ready = self
            .pending_delta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(ready) = ready {
            let _ = self.commit_draft(ready.draft);
        }
    }

    /// Persists exactly one draft and retains the committed envelope.
    fn commit_draft(&self, draft: SemanticEventDraft) -> Option<CoreEventEnvelope> {
        match self.committer.commit(vec![draft]) {
            Ok(mut committed) => {
                let event = committed.pop()?;
                self.last_commit_epoch_seconds
                    .store(epoch_seconds(), std::sync::atomic::Ordering::Relaxed);
                let sequence = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    state.events.push(event.clone());
                    state.events.len()
                };
                // A crash report must say how far the history had got, so the
                // process records its newest committed sequence as it commits.
                super::crash_report::note_committed_sequence(sequence as u64);
                Some(event)
            }
            Err(error) => {
                self.cancellation.cancel();
                self.state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .commit_error = Some(error);
                None
            }
        }
    }

    pub(crate) fn ensure_healthy(&self) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .commit_error
            .clone()
            .map_or(Ok(()), Err)
    }

    pub(crate) fn events(&self) -> Vec<CoreEventEnvelope> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .events
            .clone()
    }

    fn start_span(
        &self,
        span_id: String,
        parent_span_id: Option<String>,
        span_kind: &str,
        semantic_role: &str,
        title: String,
        input: Option<Value>,
        details: Value,
    ) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.started_spans.contains(&span_id) {
                return;
            }
            if let Some(parent) = parent_span_id.as_ref() {
                if !state.started_spans.contains(parent) || state.terminal_spans.contains(parent) {
                    self.cancellation.cancel();
                    state.commit_error = Some(format!(
                        "span '{span_id}' cannot start under missing or terminal parent '{parent}'"
                    ));
                    return;
                }
                state.parent_spans.insert(span_id.clone(), parent.clone());
            }
            state.started_spans.insert(span_id.clone());
        }
        let mut payload = json!({
            "schemaVersion": 1,
            "requestId": self.request_id,
            "runId": self.run_id,
            "spanId": span_id,
            "parentSpanId": parent_span_id,
            "spanKind": span_kind,
            "semanticRole": semantic_role,
            "title": title,
            "status": "running",
            "createdAt": now_label(),
            "hasInput": input.is_some(),
            "input": input,
        });
        merge_details(&mut payload, details);
        self.publish(SemanticEventDraft::new("span.started", payload));
    }

    fn update_span(&self, span_id: &str, status: &str, body: String, details: Value) {
        let mut payload = json!({
            "schemaVersion": 1,
            "requestId": self.request_id,
            "runId": self.run_id,
            "spanId": span_id,
            "status": status,
            "body": body,
            "createdAt": now_label(),
        });
        merge_details(&mut payload, details);
        self.publish(SemanticEventDraft::new("span.updated", payload));
    }

    fn terminal_span(
        &self,
        span_id: &str,
        status: &str,
        body: String,
        output: Option<Value>,
        details: Value,
    ) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.terminal_spans.contains(span_id) {
                return;
            }
            if !state.started_spans.contains(span_id) {
                self.cancellation.cancel();
                state.commit_error = Some(format!(
                    "span '{span_id}' cannot terminate before it starts"
                ));
                return;
            }
            if let Some(open_child) = state.parent_spans.iter().find_map(|(child, parent)| {
                (parent == span_id && !state.terminal_spans.contains(child)).then_some(child)
            }) {
                self.cancellation.cancel();
                state.commit_error = Some(format!(
                    "span '{span_id}' cannot terminate while child '{open_child}' is open"
                ));
                return;
            }
            state.terminal_spans.insert(span_id.to_owned());
        }
        let kind = match status {
            "cancelled" | "skipped" => "span.cancelled",
            "completed" | "succeeded" => "span.completed",
            _ => "span.failed",
        };
        let mut payload = json!({
            "schemaVersion": 1,
            "requestId": self.request_id,
            "runId": self.run_id,
            "spanId": span_id,
            "status": status,
            "body": body,
            "createdAt": now_label(),
            "hasOutput": output.is_some(),
            "output": output,
        });
        merge_details(&mut payload, details);
        self.publish(SemanticEventDraft::new(kind, payload));
    }

    fn agent_loop_span(&self) -> String {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(span_id) = &state.active_subagent_span
            && state.started_spans.contains(span_id)
            && !state.terminal_spans.contains(span_id)
        {
            return span_id.clone();
        }
        let parent = state
            .active_model_node
            .clone()
            .unwrap_or_else(|| self.run_span_id());
        if let Some(span_id) = &state.agent_loop_span
            && !state.terminal_spans.contains(span_id)
            && state.parent_spans.get(span_id) == Some(&parent)
        {
            return span_id.clone();
        }
        let span_id = format!("span.agent-loop.{}.{}", self.request_id, parent);
        state.agent_loop_span = Some(span_id.clone());
        drop(state);
        self.start_span(
            span_id.clone(),
            Some(parent),
            "agent_loop",
            "agent_loop",
            "Agent".to_owned(),
            None,
            Value::Null,
        );
        span_id
    }

    pub(crate) fn publish_graph_activity(&self, activity: &GraphNodeActivityV1) {
        // A repeated iteration is a distinct activation of the same node, and an
        // exit-condition evaluation is its own observation of the header.
        let observation = match activity.status.as_str() {
            "evaluated" | "limit-exceeded" => format!(":{}", activity.status),
            _ => String::new(),
        };
        let span_id = match &activity.loop_frame {
            Some(frame) => format!(
                "span.node.{}.{}.{}#{}{observation}",
                self.run_id, self.request_id, activity.node_id, frame.iteration
            ),
            None => format!(
                "span.node.{}.{}.{}{observation}",
                self.run_id, self.request_id, activity.node_id
            ),
        };
        let mut details = json!({
            "nodeId": activity.node_id,
            "nodeType": activity.node_type,
            "label": activity.label,
        });
        if let Some(frame) = &activity.loop_frame {
            details["loopHeaderId"] = json!(frame.header_id);
            details["iteration"] = json!(frame.iteration);
            match frame.maximum_iterations {
                Some(maximum) => details["maximumIterations"] = json!(maximum),
                // The loop declares no cap: it repeats until its exit condition
                // holds, which the evidence states rather than implies.
                None => details["unbounded"] = json!(true),
            }
        }
        if activity.status == "started" {
            self.start_span(
                span_id.clone(),
                Some(self.run_span_id()),
                "graph_node",
                &activity.node_type,
                activity.label.clone(),
                activity.input.clone(),
                details,
            );
            if matches!(activity.node_type.as_str(), "agent" | "model_call") {
                self.state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .active_model_node = Some(span_id);
            } else if matches!(activity.node_type.as_str(), "tool" | "external_agent") {
                // An external-agent node owns its delegation call directly, just
                // like an explicit tool node. It has no Agent-loop wrapper, so
                // creating one here would leave an orphan span that no Agent node
                // can settle - and the Run span could then never terminate.
                self.state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .active_tool_node = Some(span_id);
            }
            return;
        }
        self.start_span(
            span_id.clone(),
            Some(self.run_span_id()),
            "graph_node",
            &activity.node_type,
            activity.label.clone(),
            activity.input.clone(),
            details.clone(),
        );
        if activity.status == "waiting" {
            self.update_span(&span_id, "waiting", activity.summary.clone(), details);
            return;
        }
        if self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .active_model_node
            .as_deref()
            == Some(span_id.as_str())
        {
            self.settle_agent_loop(&activity.status, activity.output.clone());
        }
        self.terminal_span(
            &span_id,
            &activity.status,
            activity.summary.clone(),
            activity.output.clone(),
            details,
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.active_model_node.as_deref() == Some(span_id.as_str()) {
            state.active_model_node = None;
            state.agent_loop_span = None;
        }
        if state.active_tool_node.as_deref() == Some(span_id.as_str()) {
            state.active_tool_node = None;
        }
    }

    pub(crate) fn publish_tool_started(&self, call: &aworkit_capability_host::ModelToolCallV1) {
        let span_id = format!("span.tool.{}", call.call_id);
        // An in-process delegated child and an external product session are
        // different things: the timeline, lineage and context inspection all
        // need to tell them apart, so each carries its own marker.
        let span_kind = match call.capability_id.as_str() {
            "tool.subagent" | "tool.subagent_fork" => "subagent",
            "tool.subagent_codex" | "tool.subagent_claude_code" => "external_agent",
            _ => "tool_call",
        };
        let causation = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .tool_requests
            .get(&call.call_id)
            .cloned();
        // Explicit Tool nodes own their calls directly. Creating an Agent loop
        // here leaves an orphan span because no Agent node can settle that loop.
        let graph_parent = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state
                .active_subagent_span
                .clone()
                .or_else(|| state.active_tool_node.clone())
        };
        self.start_span(
            span_id.clone(),
            Some(graph_parent.unwrap_or_else(|| self.agent_loop_span())),
            span_kind,
            "tool",
            call.capability_id.clone(),
            Some(tool_call_input(call)),
            json!({
                "callId": call.call_id,
                "capabilityId": call.capability_id,
                "causationEventId": causation,
            }),
        );
        if call.capability_id == "tool.subagent" {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !state.terminal_spans.contains(&span_id) {
                state.active_subagent_span = Some(span_id);
            }
        }
    }

    pub(crate) fn publish_tool_terminal(
        &self,
        call: &aworkit_capability_host::ModelToolCallV1,
        status: &str,
        body: String,
        output: Value,
    ) {
        let span_id = format!("span.tool.{}", call.call_id);
        self.publish_tool_started(call);
        self.terminal_span(
            &span_id,
            status,
            body,
            Some(output),
            json!({
                "callId": call.call_id,
                "capabilityId": call.capability_id,
            }),
        );
        if call.capability_id == "tool.subagent" {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.active_subagent_span.as_deref() == Some(span_id.as_str()) {
                state.active_subagent_span = None;
            }
        }
    }

    /// Keeps an approval-gated tool span open across suspension. The resumed
    /// command will rehydrate this same span and close it with the actual
    /// approved or denied settlement.
    pub(crate) fn publish_tool_waiting(
        &self,
        call: &aworkit_capability_host::ModelToolCallV1,
        body: String,
        output: Value,
    ) {
        let span_id = format!("span.tool.{}", call.call_id);
        self.publish_tool_started(call);
        self.update_span(
            &span_id,
            "waiting",
            body,
            json!({
                "callId": call.call_id,
                "capabilityId": call.capability_id,
                "output": output,
            }),
        );
    }

    fn settle_agent_loop(&self, status: &str, output: Option<Value>) {
        let span_id = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .agent_loop_span
            .clone();
        if let Some(span_id) = span_id {
            if status == "waiting" || status == "awaiting_approval" {
                self.update_span(
                    &span_id,
                    "waiting",
                    "Agent is waiting.".to_owned(),
                    Value::Null,
                );
            } else {
                self.terminal_span(
                    &span_id,
                    status,
                    "Agent loop settled.".to_owned(),
                    output,
                    Value::Null,
                );
            }
        }
    }
}

#[derive(Default)]
struct ModelObserverState {
    turn: u32,
    current_model_span: Option<String>,
    /// The acting model of the open span, recorded when the span starts so a
    /// usage row never has to guess which model it belongs to.
    current_model_id: Option<String>,
}

/// Converts provider callbacks into ModelCall-scoped semantic events.
pub(crate) struct ModelRunEventObserver {
    stream: Arc<RunEventStream>,
    /// The acting model this pass resolved, when the caller knows it. Every
    /// model span of this observer names it.
    model_id: Option<String>,
    state: Mutex<ModelObserverState>,
}

impl ModelRunEventObserver {
    pub(crate) fn new(stream: Arc<RunEventStream>) -> Self {
        Self::for_model(stream, None)
    }

    /// Builds an observer that attributes every model call to one model id.
    pub(crate) fn for_model(stream: Arc<RunEventStream>, model_id: Option<String>) -> Self {
        // Approval resume creates a fresh observer for the same durable
        // request. Continue after the highest committed turn so a new provider
        // callback can never target an already-terminal model span.
        let turn = stream
            .events()
            .iter()
            .filter(|event| {
                event.kind == "span.started"
                    && event.payload.get("spanKind").and_then(Value::as_str) == Some("model_call")
            })
            .filter_map(|event| {
                event
                    .payload
                    .get("turn")
                    .and_then(Value::as_u64)
                    .and_then(|turn| u32::try_from(turn).ok())
            })
            .max()
            .unwrap_or(0);
        Self {
            stream,
            model_id,
            state: Mutex::new(ModelObserverState {
                turn,
                current_model_span: None,
                current_model_id: None,
            }),
        }
    }

    fn current_model_span(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current_model_span
            .clone()
    }

    fn content_delta(&self, channel: &str, text: &str, classification: &str) {
        let Some(span_id) = self.current_model_span() else {
            return;
        };
        self.stream.publish(SemanticEventDraft::new(
            "span.content_delta",
            json!({
                "schemaVersion": 1,
                "requestId": self.stream.request_id,
                "runId": self.stream.run_id,
                "spanId": span_id,
                "channel": channel,
                "sourceClassification": classification,
                "append": text,
                "body": text,
                "status": "running",
                "createdAt": now_label(),
            }),
        ));
    }

    fn usage(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        cache: aworkit_capability_host::ModelCacheUsageV1,
    ) {
        let Some(span_id) = self.current_model_span() else {
            return;
        };
        // The model identity of the open span travels with the usage row: a
        // Resident's daily accounting prices exactly the model named here and
        // never has to guess one from the surrounding evidence.
        let model_id = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current_model_id
            .clone();
        let mut payload = json!({
            "schemaVersion": 1,
            "requestId": self.stream.request_id,
            "runId": self.stream.run_id,
            "spanId": span_id,
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "cache": cache,
            "createdAt": now_label(),
        });
        if let Some(model_id) = model_id {
            payload["modelId"] = json!(model_id);
        }
        self.stream
            .publish(SemanticEventDraft::new("span.usage", payload));
    }

    fn tool_requested(&self, call: &aworkit_capability_host::ModelToolCallV1) {
        let Some(span_id) = self.current_model_span() else {
            return;
        };
        if let Some(event) = self.stream.publish(SemanticEventDraft::new(
            "tool.requested",
            json!({
                "schemaVersion": 1,
                "requestId": self.stream.request_id,
                "runId": self.stream.run_id,
                "spanId": span_id,
                "callId": call.call_id,
                "capabilityId": call.capability_id,
                "input": tool_call_input(call),
                "createdAt": now_label(),
            }),
        )) {
            self.stream
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .tool_requests
                .insert(call.call_id.clone(), event.event_id);
        }
    }

    pub(crate) fn settle(&self, status: &str) {
        let current = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current_model_span
            .take();
        if let Some(span_id) = current {
            self.stream.terminal_span(
                &span_id,
                status,
                "Model call ended without a normal provider completion.".to_owned(),
                None,
                Value::Null,
            );
        }
    }

    pub(crate) fn reasoning_snapshot(&self) -> Option<(String, String)> {
        let mut body = String::new();
        let mut category = None;
        for event in self.stream.events() {
            if event.kind != "span.content_delta"
                || event.payload.get("channel").and_then(Value::as_str) != Some("reasoning")
            {
                continue;
            }
            if let Some(text) = event.payload.get("append").and_then(Value::as_str) {
                body.push_str(text);
            }
            category = event
                .payload
                .get("sourceClassification")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(category);
        }
        (!body.is_empty()).then(|| {
            (
                body,
                category.unwrap_or_else(|| "source_provided".to_owned()),
            )
        })
    }
}

impl Drop for RunEventStream {
    fn drop(&mut self) {
        // A provider stream can end between chunks; never lose its tail.
        let ready = self
            .pending_delta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(ready) = ready {
            let _ = self.commit_draft(ready.draft);
        }
    }
}

/// Streamed text may only merge while it targets the same span and channel.
fn same_delta_target(left: &SemanticEventDraft, right: &SemanticEventDraft) -> bool {
    left.kind == right.kind
        && left.payload.get("spanId") == right.payload.get("spanId")
        && left.payload.get("channel") == right.payload.get("channel")
        && left.payload.get("sourceClassification") == right.payload.get("sourceClassification")
}

/// Appends streamed text, keeping the merged event's original start time.
fn append_delta_text(target: &mut Value, incoming: &Value) {
    let text = incoming
        .get("append")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if text.is_empty() {
        return;
    }
    for field in ["append", "body"] {
        let merged = match target.get(field).and_then(Value::as_str) {
            Some(existing) => format!("{existing}{text}"),
            None => text.to_owned(),
        };
        target[field] = json!(merged);
    }
}

fn delta_text_len(payload: &Value) -> usize {
    payload
        .get("append")
        .and_then(Value::as_str)
        .map_or(0, str::len)
}

impl ModelEventObserverV1 for ModelRunEventObserver {
    fn model_turn_started(&self, input: &Value) {
        let canonical = self
            .stream
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepared_text_context
            .take()
            .filter(|(wire, _)| wire == input)
            .map(|(_, canonical)| canonical);
        let turn = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.turn = state.turn.saturating_add(1);
            state.turn
        };
        let span_id = format!("span.model.{}.turn.{turn}", self.stream.request_id);
        self.stream.start_span(
            span_id.clone(),
            Some(self.stream.agent_loop_span()),
            "model_call",
            "model_call",
            format!("Model call {turn}"),
            Some(canonical.unwrap_or_else(|| input.clone())),
            match &self.model_id {
                Some(model_id) => json!({"turn": turn, "modelId": model_id}),
                None => json!({"turn": turn}),
            },
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.current_model_span = Some(span_id);
        state.current_model_id = self.model_id.clone();
    }

    fn model_event(&self, event: &ModelEventV1) {
        match event {
            ModelEventV1::ReasoningRaw(text) => {
                self.content_delta("reasoning", text, "source_provided")
            }
            ModelEventV1::ReasoningSummary(text) => {
                self.content_delta("reasoning", text, "summary")
            }
            ModelEventV1::Progress(text) => self.content_delta("progress", text, "progress"),
            ModelEventV1::AssistantOutput(text) => {
                self.content_delta("assistant_output", text, "assistant_output")
            }
            ModelEventV1::Usage {
                input_tokens,
                output_tokens,
                cache,
            } => self.usage(*input_tokens, *output_tokens, *cache),
        }
    }

    fn model_tool_event(&self, event: &ModelToolEventV1) {
        match event {
            ModelToolEventV1::ReasoningRaw { text } => {
                self.content_delta("reasoning", text, "source_provided")
            }
            ModelToolEventV1::ReasoningSummary { text } => {
                self.content_delta("reasoning", text, "summary")
            }
            ModelToolEventV1::Progress { text } => self.content_delta("progress", text, "progress"),
            ModelToolEventV1::ToolCall { call } => self.tool_requested(call),
            ModelToolEventV1::AssistantOutput { text } => {
                self.content_delta("assistant_output", text, "assistant_output")
            }
            ModelToolEventV1::Usage {
                input_tokens,
                output_tokens,
                cache,
            } => self.usage(*input_tokens, *output_tokens, *cache),
        }
    }

    fn model_turn_completed(&self, output: &Value, status: &str) {
        let current = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current_model_span
            .take();
        if let Some(span_id) = current {
            let body = output
                .get("error")
                .filter(|_| status == "failed")
                .and_then(Value::as_str)
                .unwrap_or(
                    "The model call ended without a terminal result and no cause reached the \
                     observer.",
                );
            self.stream.terminal_span(
                &span_id,
                status,
                body.to_owned(),
                Some(output.clone()),
                Value::Null,
            );
        }
    }
}

fn rehydrate_state(
    request_id: &str,
    run_id: &str,
    events: &[Arc<CoreEventEnvelope>],
) -> RunEventState {
    let mut state = RunEventState::default();
    let mut model_nodes = Vec::new();
    let mut tool_nodes = Vec::new();
    let mut agent_loops = Vec::new();
    let mut subagents = Vec::new();
    for event in events.iter().map(AsRef::as_ref) {
        if event.payload.get("requestId").and_then(Value::as_str) != Some(request_id)
            || event.payload.get("runId").and_then(Value::as_str) != Some(run_id)
        {
            continue;
        }
        if event.kind == "span.started" {
            if let Some(span_id) = event.span_id.clone() {
                state.started_spans.insert(span_id.clone());
                if let Some(parent) = event.payload.get("parentSpanId").and_then(Value::as_str) {
                    state
                        .parent_spans
                        .insert(span_id.clone(), parent.to_owned());
                }
                match event.payload.get("spanKind").and_then(Value::as_str) {
                    Some("agent_loop") => agent_loops.push(span_id.clone()),
                    Some("subagent" | "external_agent") => subagents.push(span_id.clone()),
                    Some("graph_node")
                        if matches!(
                            event.payload.get("semanticRole").and_then(Value::as_str),
                            Some("tool" | "external_agent")
                        ) =>
                    {
                        tool_nodes.push(span_id);
                    }
                    Some("graph_node")
                        if matches!(
                            event.payload.get("semanticRole").and_then(Value::as_str),
                            Some("agent" | "model_call")
                        ) =>
                    {
                        model_nodes.push(span_id);
                    }
                    _ => {}
                }
            }
        } else if matches!(
            event.kind.as_str(),
            "span.completed" | "span.failed" | "span.cancelled"
        ) {
            if let Some(span_id) = event.span_id.clone() {
                state.terminal_spans.insert(span_id);
            }
        } else if event.kind == "tool.requested" {
            if let Some(call_id) = event.payload.get("callId").and_then(Value::as_str) {
                state
                    .tool_requests
                    .insert(call_id.to_owned(), event.event_id.clone());
            }
        }
        state.events.push(event.clone());
    }
    state.active_model_node = model_nodes
        .into_iter()
        .rev()
        .find(|span_id| !state.terminal_spans.contains(span_id));
    state.active_tool_node = tool_nodes
        .into_iter()
        .rev()
        .find(|span_id| !state.terminal_spans.contains(span_id));
    state.agent_loop_span = state.active_model_node.as_ref().and_then(|parent| {
        agent_loops.into_iter().rev().find(|span_id| {
            !state.terminal_spans.contains(span_id)
                && state.parent_spans.get(span_id) == Some(parent)
        })
    });
    state.active_subagent_span = subagents
        .into_iter()
        .rev()
        .find(|span_id| !state.terminal_spans.contains(span_id));
    state
}

fn merge_details(target: &mut Value, details: Value) {
    let (Some(target), Value::Object(details)) = (target.as_object_mut(), details) else {
        return;
    };
    target.extend(details);
}

/// Provider correlation stays available without leaking provider-private
/// context into the user-visible semantic stream.
fn tool_call_input(call: &aworkit_capability_host::ModelToolCallV1) -> Value {
    json!({
        "callId": call.call_id,
        "providerCallId": call.provider_call_id,
        "capabilityId": call.capability_id,
        "name": call.name,
        "arguments": call.arguments,
    })
}

fn now_label() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::semantic_events::ephemeral_semantic_event_committer;
    mod tool_nodes;

    #[test]
    fn capability_warnings_are_reported_once_and_rearm_when_the_condition_clears() {
        let committer = ephemeral_semantic_event_committer();
        // Each pass composes a fresh stream, exactly as the pipeline does, so
        // the deduplication can only come from committed evidence.
        let pass = |warnings: &[&str]| {
            let stream = RunEventStream::new(
                "request.warnings".into(),
                "run.warnings".into(),
                committer.clone(),
                CancellationToken::default(),
            );
            stream
                .capability_warnings(&json!({"capabilityWarnings": warnings}))
                .unwrap();
        };
        let committed = |kind: &str, suffix: &str| {
            committer
                .committed_events()
                .unwrap()
                .into_iter()
                .filter(|event| event.kind == kind)
                .filter(|event| {
                    event.payload["message"]
                        .as_str()
                        .is_some_and(|message| message.ends_with(suffix))
                })
                .count()
        };
        // The recorded Chat's shape: the same distinct warning on every one of
        // seven passes is committed once.
        for _ in 0..7 {
            pass(&["mcp://comfyui.bridge/a"]);
        }
        assert_eq!(committed("workflow.capability-warning", "/a"), 1);
        // A second warning is not suppressed by the first one's condition.
        pass(&["mcp://comfyui.bridge/b"]);
        assert_eq!(committed("workflow.capability-warning", "/b"), 1);
        assert_eq!(committed("workflow.capability-warning", "/a"), 1);
        // The first condition cleared when the pass stopped reporting it, so it
        // re-arms and notifies again when it returns.
        assert_eq!(committed("workflow.capability-warning-cleared", "/a"), 1);
        pass(&["mcp://comfyui.bridge/a"]);
        assert_eq!(committed("workflow.capability-warning", "/a"), 2);
        assert_eq!(committed("workflow.capability-warning-cleared", "/b"), 1);
        // Only run evidence is written: no conversation message or model context
        // is produced, so the notice never reaches the model.
        assert!(
            committer
                .committed_events()
                .unwrap()
                .iter()
                .all(
                    |event| !matches!(event.kind.as_str(), "message.user" | "message.assistant")
                        && !event.kind.starts_with("context.")
                )
        );
    }

    #[test]
    fn streamed_text_is_coalesced_without_losing_or_reordering_content() {
        let stream = Arc::new(RunEventStream::new(
            "request.coalesce".into(),
            "run.coalesce".into(),
            ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        let observer = ModelRunEventObserver::new(stream.clone());
        observer.model_turn_started(&json!({"messages": []}));
        let fragments = ["one ", "two ", "three ", "four ", "five "];
        for fragment in fragments {
            observer.model_event(&ModelEventV1::AssistantOutput(fragment.to_owned()));
        }
        // A settled span is an ordering boundary: pending text must be durable
        // before the model call reports completion.
        observer.model_turn_completed(&json!({}), "completed");

        let events = stream.events();
        let deltas: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "span.content_delta")
            .collect();
        let merged: String = deltas
            .iter()
            .filter_map(|event| event.payload.get("append").and_then(Value::as_str))
            .collect();
        assert_eq!(merged, "one two three four five ");
        assert!(
            !deltas.is_empty() && deltas.len() < fragments.len(),
            "streamed fragments must merge into fewer events, got {}",
            deltas.len()
        );
        assert!(deltas.iter().all(|event| event.span_id.is_some()));
        let last_delta = events
            .iter()
            .rposition(|event| event.kind == "span.content_delta")
            .expect("merged delta");
        let completed = events
            .iter()
            .position(|event| event.kind == "span.completed")
            .expect("model completion");
        assert!(
            last_delta < completed,
            "merged text must be committed before the terminal event"
        );
    }

    #[test]
    fn streamed_text_is_flushed_when_the_command_ends_between_chunks() {
        let committer = ephemeral_semantic_event_committer();
        let observer = ModelRunEventObserver::new(Arc::new(RunEventStream::new(
            "request.tail".into(),
            "run.tail".into(),
            committer.clone(),
            CancellationToken::default(),
        )));
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_event(&ModelEventV1::AssistantOutput("tail".into()));
        // The command can end between chunks, before any ordering boundary: the
        // last fragment must still reach durable history.
        drop(observer);

        let events = committer.committed_events().expect("committed events");
        let merged: String = events
            .iter()
            .filter(|event| event.kind == "span.content_delta")
            .filter_map(|event| event.payload.get("append").and_then(Value::as_str))
            .collect();
        assert_eq!(merged, "tail");
    }

    #[test]
    fn model_tool_model_sequence_uses_sibling_spans_and_committed_order() {
        let stream = Arc::new(RunEventStream::new(
            "request.1".into(),
            "run.1".into(),
            ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        let observer = ModelRunEventObserver::new(stream.clone());
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_tool_event(&ModelToolEventV1::ReasoningRaw {
            text: "Need files".into(),
        });
        let call = aworkit_capability_host::ModelToolCallV1 {
            call_id: "call.1".into(),
            provider_call_id: Some("call.1".into()),
            capability_id: "tool.files.list".into(),
            name: "list_files".into(),
            arguments: json!({"path":"."}),
            provider_context: None,
        };
        observer.model_tool_event(&ModelToolEventV1::ToolCall { call: call.clone() });
        observer.model_tool_event(&ModelToolEventV1::Usage {
            input_tokens: 11,
            output_tokens: 7,
            cache: aworkit_capability_host::ModelCacheUsageV1 {
                cached_input_tokens: Some(8),
                cache_miss_input_tokens: Some(3),
                ..Default::default()
            },
        });
        observer.model_turn_completed(&json!({"toolCall":"call.1"}), "completed");
        stream.publish_tool_started(&call);
        stream.publish_tool_terminal(&call, "completed", "Listed files".into(), json!(["a"]));
        observer.model_turn_started(&json!({"toolResult":["a"]}));

        let events = stream.events();
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0].sequence + 1 == pair[1].sequence)
        );
        let tool_start = events
            .iter()
            .find(|event| {
                event.kind == "span.started" && event.span_id.as_deref() == Some("span.tool.call.1")
            })
            .expect("tool start");
        let tool_parent = tool_start
            .payload
            .get("parentSpanId")
            .and_then(Value::as_str)
            .expect("tool parent");
        assert!(tool_parent.starts_with("span.agent-loop.request.1."));
        assert!(tool_start.causation_event_id.is_some());
        assert!(events.iter().any(|event| {
            event.kind == "span.usage"
                && event.payload.get("inputTokens").and_then(Value::as_u64) == Some(11)
                && event.payload["cache"]["cachedInputTokens"] == 8
                && event.payload["cache"]["cacheMissInputTokens"] == 3
                && event.payload.get("outputTokens").and_then(Value::as_u64) == Some(7)
        }));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "span.started"
                    && event.payload.get("spanKind").and_then(Value::as_str) == Some("model_call"))
                .count(),
            2
        );
    }

    #[test]
    fn subagent_model_and_tool_spans_remain_owned_by_the_subagent() {
        let stream = Arc::new(RunEventStream::new(
            "request.subagent".into(),
            "run.subagent".into(),
            ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        let observer = ModelRunEventObserver::new(stream.clone());
        let subagent = aworkit_capability_host::ModelToolCallV1 {
            call_id: "call.subagent".into(),
            provider_call_id: Some("call.subagent".into()),
            capability_id: "tool.subagent".into(),
            name: "spawn_subagent".into(),
            arguments: json!({"task":"Inspect the project"}),
            provider_context: None,
        };
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_tool_event(&ModelToolEventV1::ToolCall {
            call: subagent.clone(),
        });
        observer.model_turn_completed(&json!({"toolCall":"call.subagent"}), "completed");
        stream.publish_tool_started(&subagent);

        observer.model_turn_started(&json!({"messages":["Inspect the project"]}));
        observer.model_tool_event(&ModelToolEventV1::ReasoningRaw {
            text: "I should list the files.".into(),
        });
        let child_tool = aworkit_capability_host::ModelToolCallV1 {
            call_id: "call.child.list".into(),
            provider_call_id: Some("call.child.list".into()),
            capability_id: "tool.files.list".into(),
            name: "list_files".into(),
            arguments: json!({"path":"."}),
            provider_context: None,
        };
        observer.model_tool_event(&ModelToolEventV1::ToolCall {
            call: child_tool.clone(),
        });
        observer.model_turn_completed(&json!({"toolCall":"call.child.list"}), "completed");
        stream.publish_tool_started(&child_tool);
        stream.publish_tool_terminal(
            &child_tool,
            "completed",
            "Listed files".into(),
            json!(["Cargo.toml"]),
        );
        observer.model_turn_started(&json!({"toolResult":["Cargo.toml"]}));
        observer.model_tool_event(&ModelToolEventV1::AssistantOutput {
            text: "The project contains Cargo.toml.".into(),
        });
        observer.model_turn_completed(
            &json!({"assistant":"The project contains Cargo.toml."}),
            "completed",
        );
        stream.publish_tool_terminal(
            &subagent,
            "completed",
            "Subagent completed".into(),
            json!({"finalText":"The project contains Cargo.toml."}),
        );

        let events = stream.events();
        let subagent_span = "span.tool.call.subagent";
        let child_starts = events.iter().filter(|event| {
            event.kind == "span.started"
                && matches!(
                    event.payload.get("spanKind").and_then(Value::as_str),
                    Some("model_call" | "tool_call")
                )
                && event.payload.get("parentSpanId").and_then(Value::as_str) == Some(subagent_span)
        });
        assert_eq!(
            child_starts.count(),
            3,
            "two child model calls and one child tool"
        );
        assert!(events.iter().any(|event| {
            event.kind == "span.completed"
                && event.span_id.as_deref() == Some(subagent_span)
                && event.payload["output"]["finalText"]
                    == Value::String("The project contains Cargo.toml.".into())
        }));
    }

    #[test]
    fn suspended_stream_rehydrates_open_spans_without_duplicate_starts() {
        let committer = ephemeral_semantic_event_committer();
        let first = RunEventStream::new(
            "request.resume".into(),
            "run.resume".into(),
            committer.clone(),
            CancellationToken::default(),
        );
        first.publish_graph_activity(&GraphNodeActivityV1 {
            node_id: "gate.1".into(),
            node_type: "approval".into(),
            label: "Approval".into(),
            status: "started".into(),
            summary: "Approval started".into(),
            input: Some(json!({"proposal":"review"})),
            output: None,
            loop_frame: None,
        });
        first.publish_graph_activity(&GraphNodeActivityV1 {
            node_id: "gate.1".into(),
            node_type: "approval".into(),
            label: "Approval".into(),
            status: "waiting".into(),
            summary: "Waiting".into(),
            input: Some(json!({"proposal":"review"})),
            output: None,
            loop_frame: None,
        });

        let resumed = RunEventStream::new(
            "request.resume".into(),
            "run.resume".into(),
            committer,
            CancellationToken::default(),
        );
        resumed.publish_graph_activity(&GraphNodeActivityV1 {
            node_id: "gate.1".into(),
            node_type: "approval".into(),
            label: "Approval".into(),
            status: "completed".into(),
            summary: "Approved".into(),
            input: None,
            output: Some(json!({"approved":true})),
            loop_frame: None,
        });
        resumed.ensure_healthy().unwrap();

        let events = resumed.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "span.started"
                    && event.payload.get("spanKind").and_then(Value::as_str) == Some("run"))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "span.started"
                    && event.payload.get("nodeId").and_then(Value::as_str) == Some("gate.1"))
                .count(),
            1
        );
        assert!(events.iter().any(|event| {
            event.kind == "span.completed"
                && event.payload.get("nodeId").and_then(Value::as_str) == Some("gate.1")
        }));
    }

    #[test]
    fn resumed_observer_continues_after_terminal_model_turns() {
        let committer = ephemeral_semantic_event_committer();
        let first = Arc::new(RunEventStream::new(
            "request.approval-resume".into(),
            "run.approval-resume".into(),
            committer.clone(),
            CancellationToken::default(),
        ));
        first.publish_graph_activity(&GraphNodeActivityV1 {
            node_id: "agent.1".into(),
            node_type: "agent".into(),
            label: "Agent".into(),
            status: "started".into(),
            summary: "Agent started".into(),
            input: None,
            output: None,
            loop_frame: None,
        });
        let observer = ModelRunEventObserver::new(first);
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_tool_event(&ModelToolEventV1::ReasoningRaw {
            text: "I need approval.".into(),
        });
        observer.model_turn_completed(&json!({"toolCall":"call.edit"}), "completed");

        let resumed = Arc::new(RunEventStream::new(
            "request.approval-resume".into(),
            "run.approval-resume".into(),
            committer,
            CancellationToken::default(),
        ));
        let resumed_observer = ModelRunEventObserver::new(resumed.clone());
        resumed_observer.model_turn_started(&json!({"toolResult": ["approved"]}));
        resumed_observer.model_tool_event(&ModelToolEventV1::ReasoningRaw {
            text: "The edit is approved.".into(),
        });
        resumed_observer.model_turn_completed(&json!({"assistant":"done"}), "completed");
        resumed.ensure_healthy().unwrap();

        let model_spans = resumed
            .events()
            .into_iter()
            .filter(|event| {
                event.kind == "span.started"
                    && event.payload.get("spanKind").and_then(Value::as_str) == Some("model_call")
            })
            .filter_map(|event| event.span_id)
            .collect::<Vec<_>>();
        assert_eq!(
            model_spans,
            vec![
                "span.model.request.approval-resume.turn.1",
                "span.model.request.approval-resume.turn.2",
            ]
        );
    }

    #[test]
    fn approval_suspension_keeps_the_tool_span_open_for_resume() {
        let committer = ephemeral_semantic_event_committer();
        let first = Arc::new(RunEventStream::new(
            "request.tool-approval".into(),
            "run.tool-approval".into(),
            committer.clone(),
            CancellationToken::default(),
        ));
        first.publish_graph_activity(&GraphNodeActivityV1 {
            node_id: "agent.1".into(),
            node_type: "agent".into(),
            label: "Agent".into(),
            status: "started".into(),
            summary: "Agent started".into(),
            input: None,
            output: None,
            loop_frame: None,
        });
        let call = aworkit_capability_host::ModelToolCallV1 {
            call_id: "call.approved-edit".into(),
            provider_call_id: Some("call.approved-edit".into()),
            capability_id: "tool.files.edit".into(),
            name: "edit_file".into(),
            arguments: json!({"path":"notes.txt"}),
            provider_context: None,
        };
        first.publish_tool_waiting(&call, "Approval required".into(), json!({"pending":true}));
        first.ensure_healthy().unwrap();

        let resumed = RunEventStream::new(
            "request.tool-approval".into(),
            "run.tool-approval".into(),
            committer,
            CancellationToken::default(),
        );
        resumed.publish_tool_started(&call);
        resumed.publish_tool_terminal(&call, "completed", "Edited file".into(), json!({"ok":true}));
        resumed.ensure_healthy().unwrap();

        let events = resumed.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "span.started"
                    && event.span_id.as_deref() == Some("span.tool.call.approved-edit"))
                .count(),
            1
        );
        assert!(events.iter().any(|event| {
            event.kind == "span.updated"
                && event.span_id.as_deref() == Some("span.tool.call.approved-edit")
                && event.payload.get("status").and_then(Value::as_str) == Some("waiting")
        }));
        assert!(events.iter().any(|event| {
            event.kind == "span.completed"
                && event.span_id.as_deref() == Some("span.tool.call.approved-edit")
        }));
    }

    #[test]
    fn a_pass_that_stops_committing_is_reported_as_stalled_with_its_last_sequence() {
        let committer = ephemeral_semantic_event_committer();
        let stream = RunEventStream::new(
            "request.stall".into(),
            "run.stall".into(),
            committer.clone(),
            CancellationToken::default(),
        );
        stream
            .context_event("context.test", json!({"step": 1}))
            .expect("a committed step");
        let sequence = stream.committed_sequence();
        let last_commit = stream
            .last_commit_epoch_seconds
            .load(std::sync::atomic::Ordering::Relaxed);
        let now = last_commit + PASS_STALL_AFTER_SECONDS + 5;

        assert_eq!(
            report_stall_if_due(
                &stream,
                now,
                None,
                PASS_STALL_AFTER_SECONDS,
                PASS_STALL_REPEAT_SECONDS
            ),
            Some(now),
            "a silent pass is reported once its window expires"
        );
        let stall = committer
            .committed_events()
            .expect("committed events")
            .into_iter()
            .find(|event| event.kind == "chat.stall")
            .expect("the stall report is durable evidence");
        assert_eq!(stall.payload["status"], json!("stalled"));
        assert_eq!(stall.payload["lastCommittedSequence"], json!(sequence));
        assert!(stall.payload["ageSeconds"].as_u64().unwrap_or(0) >= PASS_STALL_AFTER_SECONDS);

        // A continued stall is re-reported only after the repeat window.
        assert_eq!(
            report_stall_if_due(
                &stream,
                now + 1,
                Some(now),
                PASS_STALL_AFTER_SECONDS,
                PASS_STALL_REPEAT_SECONDS
            ),
            None
        );
        assert!(
            report_stall_if_due(
                &stream,
                now + PASS_STALL_REPEAT_SECONDS,
                Some(now),
                PASS_STALL_AFTER_SECONDS,
                PASS_STALL_REPEAT_SECONDS
            )
            .is_some(),
            "a still-hung pass keeps leaving a trail"
        );
    }

    #[test]
    fn a_pass_that_is_still_committing_is_not_reported_as_stalled() {
        let committer = ephemeral_semantic_event_committer();
        let stream = RunEventStream::new(
            "request.working".into(),
            "run.working".into(),
            committer,
            CancellationToken::default(),
        );
        let last_commit = stream
            .last_commit_epoch_seconds
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            report_stall_if_due(
                &stream,
                last_commit + 10,
                None,
                PASS_STALL_AFTER_SECONDS,
                PASS_STALL_REPEAT_SECONDS
            ),
            None,
            "activity is not silence"
        );
    }

    #[test]
    fn a_usage_row_names_the_model_that_spent_it() {
        let stream = Arc::new(RunEventStream::new(
            "request.model-usage".into(),
            "run.model-usage".into(),
            ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        let observer =
            ModelRunEventObserver::for_model(Arc::clone(&stream), Some("model.chat".to_owned()));
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_event(&ModelEventV1::Usage {
            input_tokens: 11,
            output_tokens: 7,
            cache: aworkit_capability_host::ModelCacheUsageV1::default(),
        });
        let events = stream.events();
        let model_span = events
            .iter()
            .find(|event| {
                event.kind == "span.started"
                    && event.payload.get("spanKind").and_then(Value::as_str) == Some("model_call")
            })
            .expect("model span");
        assert_eq!(model_span.payload["modelId"], "model.chat");
        let usage = events
            .iter()
            .find(|event| event.kind == "span.usage")
            .expect("usage row");
        assert_eq!(usage.payload["modelId"], "model.chat");
        assert_eq!(usage.payload["inputTokens"], 11);
        assert_eq!(usage.payload["outputTokens"], 7);
        assert_eq!(usage.payload["schemaVersion"], 1);

        // An observer that was never told its model states no model rather than
        // letting accounting guess one.
        let anonymous = Arc::new(RunEventStream::new(
            "request.model-usage.anonymous".into(),
            "run.model-usage".into(),
            ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        let observer = ModelRunEventObserver::new(Arc::clone(&anonymous));
        observer.model_turn_started(&json!({"messages": []}));
        observer.model_event(&ModelEventV1::Usage {
            input_tokens: 3,
            output_tokens: 1,
            cache: aworkit_capability_host::ModelCacheUsageV1::default(),
        });
        let usage = anonymous
            .events()
            .into_iter()
            .find(|event| event.kind == "span.usage")
            .expect("anonymous usage row");
        assert!(usage.payload.get("modelId").is_none());
    }
}

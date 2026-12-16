//! A stopped pass retains graph progress; the next input resumes with fresh calls.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoppedGraphPassV1 {
    pub schema_version: u16,
    pub node_id: String,
    pub values: BTreeMap<String, Value>,
    pub completed: Vec<String>,
    pub active_edges: BTreeSet<usize>,
    /// Active loop iterations, outermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loop_frames: Vec<LoopFrameStateV1>,
    /// Last uncorrected provider tool-call diagnostic, scoped to this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub malformed_call_reason: Option<String>,
}

impl PassMachine<'_> {
    /// Restore only graph progress. Model context comes from its canonical
    /// checkpoint, and the current conversation includes the new steering input.
    pub(super) fn restore_stopped(&mut self, stopped: &StoppedGraphPassV1) -> Result<(), String> {
        if stopped.schema_version != 1
            || !self
                .compiled
                .nodes
                .iter()
                .any(|node| node.id == stopped.node_id)
            || stopped
                .active_edges
                .iter()
                .any(|index| *index >= self.compiled.edges.len())
            || stopped.completed.iter().any(|id| {
                !stopped.values.contains_key(id)
                    || !self.compiled.nodes.iter().any(|node| &node.id == id)
            })
            || stopped.values.len() != stopped.completed.len()
        {
            return Err("Stopped workflow checkpoint does not match the frozen graph".into());
        }
        self.values = stopped.values.clone();
        self.completed = stopped.completed.clone();
        self.executed = stopped.completed.iter().cloned().collect();
        self.active_edges = stopped.active_edges.clone();
        self.loop_frames = stopped
            .loop_frames
            .iter()
            .map(|frame| (frame.header_id.clone(), frame.clone()))
            .collect();
        self.loop_stack = stopped
            .loop_frames
            .iter()
            .map(|frame| frame.header_id.clone())
            .collect();
        self.steered_node = Some(stopped.node_id.clone());
        self.stopped_agent_malformed_call = stopped.malformed_call_reason.clone();
        Ok(())
    }

    pub(super) fn checkpoint_for(&self, node: &CompiledGraphNodeV1) -> StoppedGraphPassV1 {
        StoppedGraphPassV1 {
            schema_version: 1,
            node_id: node.id.clone(),
            values: self.values.clone(),
            completed: self.completed.clone(),
            active_edges: self.active_edges.clone(),
            loop_frames: self.persisted_loop_frames(),
            malformed_call_reason: self.stopped_agent_malformed_call.clone(),
        }
    }

    pub(super) fn stopped_outcome(
        &mut self,
        node: &CompiledGraphNodeV1,
        error: String,
        started: bool,
    ) -> GraphPassOutcomeV1 {
        // A standalone tool has no owning Agent to reconsider it. Preserve its
        // cancellation as input to successors instead of dispatching it again.
        if started && node.node_type == "tool" {
            self.values
                .insert(node.id.clone(), json!({"cancelled":true,"error":error}));
            self.completed.push(node.id.clone());
        }
        let mut outcome = self.failed_outcome(error);
        let mut checkpoint = self.checkpoint_for(node);
        checkpoint.malformed_call_reason = self.stopped_agent_malformed_call.take();
        outcome.stopped_state = Some(checkpoint);
        outcome
    }
}

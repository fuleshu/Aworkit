//! Generic v1 workflow-graph pass executor.
//!
//! One graph pass runs per user input on the frozen workflow document. Nodes
//! execute in deterministic topological order with implicit joins (a node runs
//! once every active predecessor settles), conditions route true/false, and the
//! pass ends at a wait or completion node. The agent node owns the standard
//! bounded model/tool loop; model_call nodes make no-tool completions with one
//! format-correction attempt for invalid structured Plan output;
//! tool nodes settle exactly one bound capability invocation through the same
//! durable authority used by the agent loop. An approval node suspends the pass
//! with a durably restorable prefix so a later decision resumes without
//! recomputing completed model work.

use std::collections::{BTreeMap, BTreeSet};

use aworkit_capability_host::{
    CancellationToken, FrozenModelGateway, ModelCacheTotalsV1, ModelCandidateV1,
    ModelDispatchEvidenceV1, ModelRequestV1, ModelResolutionPlanV1, ModelToolCallV1,
    ModelToolExchangeV1, ProviderError, project_model_events,
};
use aworkit_protocol::StableId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod context;
mod model_call;
mod steering;
pub(crate) use steering::StoppedGraphPassV1;

use super::{
    documents::{analyze_loop_regions, validate_v1_executable_catalog},
    model_tool_loop::{
        AgentContextV1, ModelToolInvocationPortV1, ModelToolLoopPendingV1, ModelToolLoopRequestV1,
        ModelToolLoopRunV1, execute_model_tool_loop_approval_v1, is_context_overflow,
        provider_recovery_notice, resume_model_tool_loop_v1,
    },
    pipeline::{MAXIMUM_PROVIDER_REQUEST_BYTES, WorkflowMessageV1},
    tool_loop::{
        StoredFileToolBindingV1, ToolApprovalChallengeV1, WorkflowToolActivityV1,
        extend_implied_job_controls, question,
    },
};

pub(crate) const MAXIMUM_GRAPH_NODES: usize = 64;
const MAXIMUM_NODE_OUTPUT_BYTES: usize = usize::MAX;
// Node context, model-call input and Agent request bounds are the pipeline's
// runaway guard, not design limits. The model's context window remains the only
// budget that governs a turn; oversize is reduced and retried, never fatal.
const MAXIMUM_AGENT_CONTEXT_BYTES: usize = MAXIMUM_PROVIDER_REQUEST_BYTES;
const MAXIMUM_MODEL_CALL_INPUT_BYTES: usize = MAXIMUM_PROVIDER_REQUEST_BYTES;
/// How many provider failures a text-only node reports in full before the notice
/// becomes a compact repeat reminder. This is a wording threshold, never a stop:
/// the node ends only on a final answer, cancellation, or an unrecoverable
/// authority denial.
const MAXIMUM_TEXT_ERROR_RECOVERIES: u32 = 32;

/// Append one context-preparation condition to a text-only turn's advisory notice.
///
/// Context preparation owns no termination: the model is told, the frozen request
/// is sent as it stands, and the node continues.
fn append_context_condition(target: &mut Option<String>, error: &str) {
    let condition = format!(
        "Aworkit context notice: this turn's context could not be fully prepared ({error}). No \
         history was discarded and no tool was replayed. Continue with the context already in this \
         conversation."
    );
    *target = Some(match target.take() {
        Some(existing) => format!("{existing}\n\n{condition}"),
        None => condition,
    });
}

fn agent_context(node: &CompiledGraphNodeV1) -> AgentContextV1 {
    AgentContextV1 {
        node_id: node.id.clone(),
        tool_ids: node
            .tool_bindings
            .iter()
            .map(|b| b.capability_id.clone())
            .collect(),
        child: None,
        compaction: super::compaction::Overlay::from_node_configuration(&node.configuration),
        fresh_context: context::fresh_context(node),
    }
}

/// New automatic-context Agents isolate their durable tool exchanges by node.
/// Keep the historical invocation identity for pre-existing frozen workflows.
fn instruction_agent_outer(
    outer: &StableId,
    node: &CompiledGraphNodeV1,
    legacy: bool,
    iteration: Option<u32>,
) -> StableId {
    if legacy && iteration.is_none() && node.tool_bindings.iter().all(|b| b.is_callable()) {
        return outer.clone();
    }
    let identity = match iteration {
        // Each iteration is its own invocation: its context lineage, tool
        // exchanges and checkpoint are new immutable revisions rather than
        // shared mutable state.
        Some(iteration) => format!("{outer}:{}#{}", node.id, iteration),
        None => format!("{outer}:{}", node.id),
    };
    StableId::parse(format!(
        "invocation.agent.{:x}",
        Sha256::digest(identity.as_bytes())
    ))
    .expect("digest is a valid invocation identity")
}

/// Per-node transport recovery and tool-output bounds. Cumulative token usage
/// is reported for the run and never terminates its execution.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GraphPassBudgetV1 {
    pub maximum_timeout_recoveries: u32,
    pub maximum_tool_output_bytes: usize,
}

/// The bounded-loop frame one activity ran in: which loop, which iteration, and
/// the bound the limits controller charges.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphLoopFrameV1 {
    pub header_id: String,
    pub iteration: u32,
    /// The author's declared cap, absent for a loop that repeats until its
    /// frozen exit condition holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_iterations: Option<u32>,
}

/// What running one node produced for the pass.
enum NodeStep {
    /// The node settled and its value is available to successors.
    Value,
    /// There was nothing to do: the node already ran this pass, or its branch
    /// was not taken.
    Skipped,
    /// The pass ends with this outcome.
    Done(GraphPassOutcomeV1),
}

/// The three frozen routes a loop header declares.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoopRouteV1 {
    Body,
    Exit,
    Fallback,
}

/// Durable progress of one active loop iteration. A suspension inside a region
/// resumes exactly this iteration instead of replaying settled work.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LoopFrameStateV1 {
    pub header_id: String,
    pub iteration: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completed_this_iteration: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphNodeActivityV1 {
    pub node_id: String,
    pub node_type: String,
    pub label: String,
    pub status: String,
    pub summary: String,
    /// Exact normalized value presented to the node when it became active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    /// Exact bounded value produced by the node, or its terminal error data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Declared-loop frame this activation belongs to, when the node ran inside
    /// one. Repeated iterations of the same node stay distinguishable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_frame: Option<GraphLoopFrameV1>,
}

/// The one durable suspension a graph pass reports.
///
/// A pass stops for exactly one reason at a time: an authority decision the
/// user must make, or a question the model asked. A question reuses the whole
/// approval suspension — identity, owner scope, resume nonce and no-replay
/// frontier — and only replaces the decision payload with the question.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphApprovalRequestV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<super::approvals::FilesystemApprovalRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_scope: Option<String>,
    pub decision_id: String,
    pub node_id: String,
    pub title: String,
    pub message: String,
    /// Set when this suspension is the model asking the user a question rather
    /// than requesting an authority decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<question::QuestionChallengeV1>,
}

/// Durable prefix snapshot written when a pass suspends at an approval node.
/// Resuming restores these values and continues from the pending node without
/// recomputing any completed model or tool work.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PendingGraphPassStateV1 {
    pub schema_version: u16,
    pub decision_id: String,
    pub invocation_id: String,
    pub request_id: String,
    pub chat_id: String,
    pub run_id: String,
    pub values: BTreeMap<String, Value>,
    pub completed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_edges: Option<BTreeSet<usize>>,
    pub pending_node_id: String,
    pub title: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_loop: Option<AgentLoopSuspensionV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_category: Option<String>,
    pub conversation: Vec<WorkflowMessageV1>,
    pub activity: Vec<GraphNodeActivityV1>,
    pub tool_activity: Vec<WorkflowToolActivityV1>,
    /// Migration sink for suspended records written before semantic events
    /// became canonical. It is never produced by the current runtime.
    #[allow(dead_code)]
    #[serde(default, rename = "runActivity", skip_serializing)]
    pub legacy_run_activity: Vec<Value>,
    pub exchanges: Vec<ModelToolExchangeV1>,
    pub input_units: u64,
    pub output_units: u64,
    /// Provider-reported cache counters accumulated before the suspension.
    /// Checkpoints written before the aggregate existed restore them as unknown.
    #[serde(default)]
    pub cached_input_units: Option<u64>,
    #[serde(default)]
    pub uncached_input_units: Option<u64>,
    pub attempted_model_turns: u32,
    pub settled_tool_calls: u32,
    #[serde(default)]
    pub timeout_recoveries: u32,
    /// Active loop frames, outermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loop_frames: Vec<LoopFrameStateV1>,
}

/// Durable agent-loop suspension captured when a PerInvocation tool call asks
/// for approval inside an agent node.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AgentLoopSuspensionV1 {
    pub node_id: String,
    pub pending: ModelToolLoopPendingV1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GraphPassStatusV1 {
    Succeeded,
    Failed,
    AwaitingApproval,
    AwaitingAnswer,
}

#[derive(Clone, Debug)]
pub(crate) struct GraphPassOutcomeV1 {
    pub status: GraphPassStatusV1,
    pub assistant_text: Option<String>,
    pub error: Option<String>,
    pub approval: Option<GraphApprovalRequestV1>,
    pub pending_state: Option<PendingGraphPassStateV1>,
    pub stopped_state: Option<StoppedGraphPassV1>,
    pub activity: Vec<GraphNodeActivityV1>,
    pub tool_activity: Vec<WorkflowToolActivityV1>,
    pub exchanges: Vec<ModelToolExchangeV1>,
    pub input_units: u64,
    pub output_units: u64,
    /// Whole-pass provider cache counters; absent when no turn reported them.
    pub cached_input_units: Option<u64>,
    pub uncached_input_units: Option<u64>,
    pub attempted_model_turns: u32,
    pub settled_tool_calls: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledGraphNodeV1 {
    pub capability_warnings: Vec<String>,
    pub id: String,
    pub node_type: String,
    pub label: String,
    pub configuration: Value,
    pub tool_bindings: Vec<StoredFileToolBindingV1>,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledGraphEdgeV1 {
    pub source: String,
    pub target: String,
    pub route: Option<String>,
}

/// One compiled bounded loop: the frozen routes, the single feedback edge that
/// closes the region, and the enclosed nodes in deterministic order.
#[derive(Clone, Debug)]
pub(crate) struct CompiledLoopV1 {
    pub body_edge: usize,
    pub exit_edge: usize,
    pub fallback_edge: usize,
    pub feedback_edge: usize,
    pub region: Vec<String>,
    pub maximum_iterations: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledModelBindingV1 {
    pub binding_id: String,
    pub version_hash: String,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledGraphPassV1 {
    pub nodes: Vec<CompiledGraphNodeV1>,
    pub edges: Vec<CompiledGraphEdgeV1>,
    pub entry_node_id: String,
    pub topological_order: Vec<String>,
    /// Declared loops by header node id.
    pub loops: BTreeMap<String, CompiledLoopV1>,
    /// Per-tier model route resolved for this pass, keyed by `modelTierId`.
    /// Empty for callers that use the one default binding.
    pub model_bindings: BTreeMap<String, CompiledModelBindingV1>,
}

/// Compiles a validated v1 workflow document into the executable pass shape.
/// Tool bindings are resolved from the frozen binding set in the exact order
/// declared by agent toolIds; a node binding an uninstalled tool fails closed.
pub(crate) fn compile_graph_pass(
    workflow: &Value,
    tool_bindings: &[StoredFileToolBindingV1],
) -> Result<CompiledGraphPassV1, String> {
    validate_v1_executable_catalog(workflow)?;
    let document_nodes = workflow["nodes"]
        .as_array()
        .ok_or_else(|| "workflow nodes are missing".to_owned())?;
    if document_nodes.len() > MAXIMUM_GRAPH_NODES {
        return Err(format!(
            "workflow graph exceeds the v1 {MAXIMUM_GRAPH_NODES}-node execution bound"
        ));
    }
    let mut nodes = Vec::with_capacity(document_nodes.len());
    let mut entry_node_id = String::new();
    for document_node in document_nodes {
        let object = document_node
            .as_object()
            .ok_or_else(|| "workflow node must be an object".to_owned())?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow node id is missing".to_owned())?
            .to_owned();
        StableId::parse(id.clone())
            .map_err(|_| format!("workflow node '{id}' id is not a valid stable identifier"))?;
        let node_type = object
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("workflow node '{id}' type is missing"))?
            .to_owned();
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| id.clone());
        let configuration = object
            .get("configuration")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut tool_bindings_for_node = Vec::new();
        match node_type.as_str() {
            "input" => {
                if entry_node_id.is_empty() {
                    entry_node_id = id.clone();
                }
            }
            "agent" => {
                let tool_ids = configuration
                    .get("toolIds")
                    .and_then(Value::as_array)
                    .map(|tool_ids| {
                        tool_ids
                            .iter()
                            .map(|tool_id| tool_id.as_str().map(str::to_owned))
                            .collect::<Option<Vec<String>>>()
                    })
                    .ok_or_else(|| {
                        format!("workflow node '{id}' toolIds must be an array of strings")
                    })?
                    .unwrap_or_default();
                for tool_id in tool_ids {
                    let binding = tool_bindings
                        .iter()
                        .find(|binding| binding.capability_id == tool_id)
                        .cloned();
                    if let Some(binding) = binding {
                        tool_bindings_for_node.push(binding);
                    }
                }
                extend_implied_job_controls(&mut tool_bindings_for_node, tool_bindings);
            }
            "tool" => {
                let tool_id = configuration
                    .get("toolId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("tool node '{id}' has no toolId"))?;
                let binding = tool_bindings
                    .iter()
                    .find(|binding| binding.capability_id == tool_id)
                    .cloned();
                if let Some(binding) = binding {
                    tool_bindings_for_node.push(binding);
                }
            }
            "external_agent" => {
                let tool_id = configuration
                    .get("toolId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("external agent node '{id}' has no toolId"))?;
                if !super::tool_loop::is_external_agent_tool(tool_id) {
                    return Err(format!(
                        "external agent node '{id}' selects '{tool_id}', which is not an installed external delegation tool"
                    ));
                }
                let binding = tool_bindings
                    .iter()
                    .find(|binding| binding.capability_id == tool_id)
                    .cloned();
                if let Some(binding) = binding {
                    tool_bindings_for_node.push(binding);
                }
            }
            _ => {}
        }
        nodes.push(CompiledGraphNodeV1 {
            capability_warnings: workflow
                .get("capabilityWarnings")
                .and_then(Value::as_array)
                .map(|warnings| {
                    warnings
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            id,
            node_type,
            label,
            configuration,
            tool_bindings: tool_bindings_for_node,
        });
    }
    if entry_node_id.is_empty() {
        return Err("workflow graph has no input node".to_owned());
    }
    let document_edges = workflow["edges"]
        .as_array()
        .ok_or_else(|| "workflow edges are missing".to_owned())?;
    let mut edges = Vec::with_capacity(document_edges.len());
    for document_edge in document_edges {
        let object = document_edge
            .as_object()
            .ok_or_else(|| "workflow transition must be an object".to_owned())?;
        let source = object
            .get("source")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow transition source is missing".to_owned())?
            .to_owned();
        let target = object
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow transition target is missing".to_owned())?
            .to_owned();
        if let Some(id) = object.get("id").and_then(Value::as_str)
            && StableId::parse(id.to_owned()).is_err()
        {
            return Err(format!(
                "workflow transition '{id}' id is not a valid stable identifier"
            ));
        }
        let route = super::documents::declared_edge_route(document_edge).map(str::to_owned);
        edges.push(CompiledGraphEdgeV1 {
            source,
            target,
            route,
        });
    }
    // Only a declared feedback edge may close a cycle; the order is computed
    // over the region-expanded graph so it stays total and deterministic.
    let node_types: BTreeMap<String, String> = nodes
        .iter()
        .map(|node| (node.id.clone(), node.node_type.clone()))
        .collect();
    let loop_iterations: BTreeMap<String, Option<u32>> = nodes
        .iter()
        .filter(|node| node.node_type == "loop")
        .map(|node| {
            let maximum = node
                .configuration
                .get("maximumIterations")
                .filter(|value| !value.is_null())
                .and_then(Value::as_u64)
                .map(|value| value as u32);
            (node.id.clone(), maximum)
        })
        .collect();
    let edge_records: Vec<(String, String, Option<String>)> = edges
        .iter()
        .map(|edge| (edge.source.clone(), edge.target.clone(), edge.route.clone()))
        .collect();
    let loops = analyze_loop_regions(&node_types, &loop_iterations, &edge_records)?
        .into_iter()
        .map(|(header_id, region)| {
            (
                header_id,
                CompiledLoopV1 {
                    body_edge: region.body_edge,
                    exit_edge: region.exit_edge,
                    fallback_edge: region.fallback_edge,
                    feedback_edge: region.feedback_edge,
                    region: region.region,
                    maximum_iterations: region.maximum_iterations,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let feedback: BTreeSet<usize> = loops.values().map(|region| region.feedback_edge).collect();
    let topological_order = topological_order(&nodes, &edges, &feedback)?;
    // Region members run in the same deterministic order as the graph.
    let position: BTreeMap<&str, usize> = topological_order
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let mut loops = loops;
    for region in loops.values_mut() {
        region
            .region
            .sort_by_key(|id| position.get(id.as_str()).copied().unwrap_or(usize::MAX));
    }
    Ok(CompiledGraphPassV1 {
        nodes,
        edges,
        entry_node_id,
        topological_order,
        loops,
        model_bindings: BTreeMap::new(),
    })
}

fn topological_order(
    nodes: &[CompiledGraphNodeV1],
    edges: &[CompiledGraphEdgeV1],
    feedback: &BTreeSet<usize>,
) -> Result<Vec<String>, String> {
    let document_order: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.as_str(), index))
        .collect();
    let mut indegree: BTreeMap<&str, usize> =
        nodes.iter().map(|node| (node.id.as_str(), 0)).collect();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (index, edge) in edges.iter().enumerate() {
        if feedback.contains(&index) {
            continue;
        }
        successors
            .entry(edge.source.as_str())
            .or_default()
            .push(edge.target.as_str());
        *indegree.entry(edge.target.as_str()).or_default() += 1;
    }
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    ready.sort_by_key(|id| document_order.get(id).copied().unwrap_or(usize::MAX));
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(id) = ready.pop() {
        order.push(id.to_owned());
        for next in successors.get(id).into_iter().flatten() {
            let degree = indegree.get_mut(next).expect("edge target exists");
            *degree -= 1;
            if *degree == 0 {
                ready.push(next);
                ready.sort_by_key(|candidate| {
                    document_order.get(candidate).copied().unwrap_or(usize::MAX)
                });
            }
        }
    }
    if order.len() != nodes.len() {
        return Err("workflow graph contains a cycle and cannot execute".to_owned());
    }
    Ok(order)
}

/// Selects the value carried into `node_id` by the first active transition
/// whose source has already executed.
///
/// A control node stores its own incoming value as its result, so an approval
/// or a routed condition hands the value on unchanged. A skipped branch never
/// activates its transition, so a successor it alone feeds stays `Null` and
/// contributes no value. The same rule makes an approval that the user rejects
/// produce no successor value at all: the pass fails before any value is read.
fn carried_value(
    edges: &[CompiledGraphEdgeV1],
    active_edges: &BTreeSet<usize>,
    executed: &BTreeSet<String>,
    values: &BTreeMap<String, Value>,
    node_id: &str,
) -> Value {
    for (index, edge) in edges.iter().enumerate() {
        if edge.target == node_id
            && active_edges.contains(&index)
            && executed.contains(&edge.source)
        {
            return values.get(&edge.source).cloned().unwrap_or(Value::Null);
        }
    }
    Value::Null
}

struct PassMachine<'a> {
    compiled: &'a CompiledGraphPassV1,
    gateway: &'a FrozenModelGateway,
    tool_authority: &'a dyn ModelToolInvocationPortV1,
    outer_invocation_id: &'a StableId,
    request_id: &'a str,
    chat_id: &'a str,
    run_id: &'a str,
    model_binding_id: &'a str,
    model_version_hash: &'a str,
    budget: GraphPassBudgetV1,
    now_epoch_millis: u64,
    conversation: Vec<WorkflowMessageV1>,
    values: BTreeMap<String, Value>,
    completed: Vec<String>,
    executed: BTreeSet<String>,
    /// Nodes this pass resolved as "branch not taken". Their outgoing
    /// transitions are inert: they neither activate nor block a successor, so a
    /// converge node reached through the taken branch still runs. A node that
    /// later executes (a re-entered loop region) is removed again.
    skipped: BTreeSet<String>,
    active_edges: BTreeSet<usize>,
    activity: Vec<GraphNodeActivityV1>,
    tool_activity: Vec<WorkflowToolActivityV1>,
    exchanges: Vec<ModelToolExchangeV1>,
    input_units: u64,
    output_units: u64,
    cache_units: ModelCacheTotalsV1,
    attempted_model_turns: u32,
    settled_tool_calls: u32,
    timeout_recoveries: u32,
    /// Provider failures reported to a text-only node's model in this pass.
    text_error_recoveries: u32,
    final_text: Option<String>,
    pending_tool_approval: Option<(GraphApprovalRequestV1, AgentLoopSuspensionV1)>,
    resume_agent_suspension: Option<(AgentLoopSuspensionV1, Option<bool>)>,
    steered_node: Option<String>,
    stopped_agent_malformed_call: Option<String>,
    activity_observer: Option<&'a dyn Fn(&GraphNodeActivityV1)>,
    checkpoint_observer: Option<&'a dyn Fn(&StoppedGraphPassV1)>,
    /// Active loop iterations by header, outermost first in `loop_stack`.
    loop_frames: BTreeMap<String, LoopFrameStateV1>,
    loop_stack: Vec<String>,
    /// The one decision this pass was resumed with, if any.
    approval_decision: Option<bool>,
}

impl<'a> PassMachine<'a> {
    /// The model route bound to one node's tier, falling back to the pass's
    /// default binding when the compiled graph carries no per-tier map.
    fn model_route_for(&self, node: &CompiledGraphNodeV1) -> (String, String) {
        if let Some(tier) = node
            .configuration
            .get("modelTierId")
            .and_then(Value::as_str)
            && let Some(route) = self.compiled.model_bindings.get(tier)
        {
            return (route.binding_id.clone(), route.version_hash.clone());
        }
        (
            self.model_binding_id.to_owned(),
            self.model_version_hash.to_owned(),
        )
    }

    fn run(
        mut self,
        pending: Option<&PendingGraphPassStateV1>,
        approval_decision: Option<bool>,
        stopped: Option<&StoppedGraphPassV1>,
        cancellation: &CancellationToken,
    ) -> GraphPassOutcomeV1 {
        if let Some(pending) = pending {
            self.values = pending.values.clone();
            self.completed = pending.completed.clone();
            self.executed = pending.completed.iter().cloned().collect();
            if let Some(edges) = &pending.active_edges {
                self.active_edges = edges.clone();
            }
            self.activity = pending.activity.clone();
            self.tool_activity = pending.tool_activity.clone();
            self.exchanges = pending.exchanges.clone();
            self.input_units = pending.input_units;
            self.output_units = pending.output_units;
            self.cache_units.cached_input_tokens = pending.cached_input_units;
            self.cache_units.cache_miss_input_tokens = pending.uncached_input_units;
            self.attempted_model_turns = pending.attempted_model_turns;
            self.settled_tool_calls = pending.settled_tool_calls;
            self.timeout_recoveries = pending.timeout_recoveries;
            self.conversation = pending.conversation.clone();
            self.resume_agent_suspension = pending
                .agent_loop
                .clone()
                .map(|suspension| (suspension, approval_decision));
        }
        if let Some(stopped) = stopped {
            if let Err(error) = self.restore_stopped(stopped) {
                return self.failed_outcome(error);
            }
        }
        // A declared loop repeats its region inside the header, so the pass
        // walks a queue instead of one fixed sweep: a node already settled by a
        // later iteration is simply left alone.
        let mut queue: std::collections::VecDeque<String> =
            self.compiled.topological_order.iter().cloned().collect();
        while let Some(node_id) = queue.pop_front() {
            match self.run_node(&node_id, cancellation) {
                NodeStep::Done(outcome) => return outcome,
                NodeStep::Value | NodeStep::Skipped => {}
            }
        }
        self.succeeded_outcome()
    }

    /// Runs one node exactly once per pass, honouring branch readiness.
    fn run_node(&mut self, node_id: &str, cancellation: &CancellationToken) -> NodeStep {
        if self.executed.contains(node_id) {
            return NodeStep::Skipped;
        }
        let Some(node) = self.compiled.nodes.iter().find(|node| node.id == node_id) else {
            return NodeStep::Done(
                self.failed_outcome(format!("compiled graph is missing node '{node_id}'")),
            );
        };
        if !self.ready(node_id) {
            self.push_activity(node, "skipped", "branch not taken");
            // Record the branch decision so a converge node downstream is not
            // held back by this node's still-active outgoing transitions.
            self.skipped.insert(node_id.to_owned());
            return NodeStep::Skipped;
        }
        // Finish pure graph bookkeeping after the last model response. A Stop
        // racing with completion must not leave a continuation that only
        // replays stale output and silently ignores the next input.
        if cancellation.is_cancelled()
            && matches!(
                node.node_type.as_str(),
                "agent" | "model_call" | "tool" | "approval" | "external_agent"
            )
        {
            return NodeStep::Done(self.stopped_outcome(
                node,
                "graph pass was cancelled".to_owned(),
                false,
            ));
        }
        if node.node_type == "loop" {
            return self.run_loop_header(node, cancellation);
        }
        if matches!(
            node.node_type.as_str(),
            "agent" | "model_call" | "tool" | "approval" | "external_agent"
        ) && let Some(observer) = self.checkpoint_observer
        {
            observer(&self.checkpoint_for(node));
        }
        self.push_activity(node, "started", "running");
        let value = if node.node_type == "approval" {
            match self.approval_decision {
                Some(true) => self.incoming_value(&node.id),
                Some(false) => {
                    self.push_activity(node, "failed", "rejected by the user");
                    return NodeStep::Done(self.failed_outcome(format!(
                        "approval '{}' was rejected by the user",
                        node.label
                    )));
                }
                None => {
                    self.push_activity(node, "waiting", "awaiting user decision");
                    return NodeStep::Done(self.pending_approval(node));
                }
            }
        } else if self
            .resume_agent_suspension
            .as_ref()
            .is_some_and(|(suspension, _)| suspension.node_id == node.id)
        {
            let (suspension, decision) = self
                .resume_agent_suspension
                .take()
                .expect("resume suspension present");
            match self.resume_agent_after_approval(
                node,
                &suspension.pending,
                decision.unwrap_or(false),
                cancellation,
            ) {
                AgentResumeOutcomeV1::Value(value) => value,
                AgentResumeOutcomeV1::Suspended(approval, next_suspension) => {
                    self.push_activity(node, "waiting", "awaiting user decision");
                    return NodeStep::Done(
                        self.pending_for_tool_approval(approval, next_suspension),
                    );
                }
                AgentResumeOutcomeV1::Failed(error) => {
                    self.push_activity(node, "failed", &error);
                    if cancellation.is_cancelled() {
                        return NodeStep::Done(self.stopped_outcome(node, error, true));
                    }
                    return NodeStep::Done(self.failed_outcome(error));
                }
            }
        } else {
            match self.execute_node(node, cancellation) {
                Ok(value) => value,
                Err(error) => {
                    self.push_activity(node, "failed", &error);
                    if cancellation.is_cancelled() {
                        return NodeStep::Done(self.stopped_outcome(node, error, true));
                    }
                    return NodeStep::Done(self.failed_outcome(error));
                }
            }
        };
        if let Some((approval, suspension)) = self.pending_tool_approval.take() {
            self.push_activity(node, "waiting", "awaiting user decision");
            return NodeStep::Done(self.pending_for_tool_approval(approval, suspension));
        }
        self.settle_node(node, value, &node_completion_summary(node));
        if matches!(node.node_type.as_str(), "wait" | "completion") {
            return NodeStep::Done(self.succeeded_outcome());
        }
        NodeStep::Value
    }

    /// Runs a bounded loop: the frozen exit condition is evaluated before each
    /// iteration, the region repeats under it, and exhausting the declared
    /// iteration bound takes the explicit fallback transition instead of
    /// stopping silently.
    fn run_loop_header(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> NodeStep {
        let Some(region) = self.compiled.loops.get(&node.id).cloned() else {
            return NodeStep::Done(
                self.failed_outcome(format!("loop node '{}' has no compiled region", node.id)),
            );
        };
        let condition = node
            .configuration
            .get("exitCondition")
            .cloned()
            .unwrap_or_else(|| json!({"kind": "always"}));
        let restored = self.loop_frames.get(&node.id).cloned();
        // A restored frame continues its iteration; everything it had not yet
        // settled runs again, and nothing it did settles twice.
        let mut runs = restored.as_ref().map_or(0, |frame| frame.iteration);
        let mut body_entered = restored.is_some();
        if let Some(frame) = &restored {
            for region_id in &region.region {
                if !frame.completed_this_iteration.contains(region_id) {
                    self.executed.remove(region_id);
                    self.skipped.remove(region_id);
                }
            }
        }
        self.loop_stack.push(node.id.clone());
        let feedback_source = self.compiled.edges[region.feedback_edge].source.clone();
        // A resumed iteration keeps the input it was admitted with: what its own
        // region produced last, unless this iteration already produced it.
        let resumed_input = restored.as_ref().and_then(|frame| {
            (!frame.completed_this_iteration.contains(&feedback_source))
                .then(|| self.values.get(&feedback_source).cloned())
                .flatten()
        });
        let mut input = resumed_input.unwrap_or_else(|| self.incoming_value(&node.id));
        self.values.insert(node.id.clone(), input.clone());
        self.executed.insert(node.id.clone());
        let opening = match region.maximum_iterations {
            Some(maximum) => format!("bounded loop, at most {maximum} iteration(s)"),
            None => "unbounded loop, repeats until its exit condition holds".to_owned(),
        };
        self.push_activity(node, "started", &opening);
        loop {
            if cancellation.is_cancelled() {
                return NodeStep::Done(self.stopped_outcome(
                    node,
                    "graph pass was cancelled".to_owned(),
                    false,
                ));
            }
            if !body_entered {
                let exit = match evaluate_predicate(&condition, &input) {
                    Ok(exit) => exit,
                    Err(error) => {
                        let message =
                            format!("loop node '{}' exit condition failed: {error}", node.id);
                        self.push_activity(node, "failed", &message);
                        self.loop_stack.pop();
                        return NodeStep::Done(self.failed_outcome(message));
                    }
                };
                let progress = match region.maximum_iterations {
                    Some(maximum) => format!("iteration {} of {maximum}", runs.max(1)),
                    None => format!("iteration {}", runs.max(1)),
                };
                self.push_activity(
                    node,
                    "evaluated",
                    &format!(
                        "{progress} · exit condition {}",
                        if exit { "true" } else { "false" }
                    ),
                );
                if exit {
                    self.activate_loop_route(&region, LoopRouteV1::Exit);
                    let summary = format!("{runs} iteration(s) · exit condition true");
                    return self.finish_loop(node, input, &summary);
                }
                if region
                    .maximum_iterations
                    .is_some_and(|maximum| runs >= maximum)
                {
                    self.activate_loop_route(&region, LoopRouteV1::Fallback);
                    let maximum = region.maximum_iterations.unwrap_or_default();
                    self.push_activity(
                        node,
                        "limit-exceeded",
                        &format!(
                            "declared iteration bound {maximum} reached; routing to the fallback transition"
                        ),
                    );
                    let summary = format!(
                        "declared iteration bound {maximum} reached · routed to the fallback transition"
                    );
                    return self.finish_loop(node, input, &summary);
                }
                runs += 1;
                self.activate_loop_route(&region, LoopRouteV1::Body);
                for region_id in &region.region {
                    self.executed.remove(region_id);
                    self.skipped.remove(region_id);
                }
                self.loop_frames.insert(
                    node.id.clone(),
                    LoopFrameStateV1 {
                        header_id: node.id.clone(),
                        iteration: runs,
                        completed_this_iteration: Vec::new(),
                    },
                );
            }
            body_entered = false;
            for region_id in region.region.clone() {
                match self.run_node(&region_id, cancellation) {
                    NodeStep::Done(outcome) => {
                        // A suspension inside the region keeps its frame so the
                        // resumed pass continues this iteration.
                        return NodeStep::Done(outcome);
                    }
                    NodeStep::Value | NodeStep::Skipped => {}
                }
            }
            // The next iteration receives what the region produced: the value
            // its entry node reads and the value the exit condition judges.
            if let Some(next) = self.values.get(&feedback_source).cloned() {
                input = next;
                self.values.insert(node.id.clone(), input.clone());
            }
        }
    }

    /// Settles the header on its exit or exhaustion route. The pass continues
    /// down that route; a loop is not a terminal node.
    fn finish_loop(&mut self, node: &CompiledGraphNodeV1, value: Value, summary: &str) -> NodeStep {
        self.loop_stack.pop();
        self.loop_frames.remove(&node.id);
        self.settle_node(node, value, summary);
        NodeStep::Value
    }

    /// Records a node's value and completion exactly once.
    fn settle_node(&mut self, node: &CompiledGraphNodeV1, value: Value, summary: &str) {
        self.values.insert(node.id.clone(), value);
        self.executed.insert(node.id.clone());
        // A node that executed this pass is no longer a skipped branch, which
        // matters when a loop re-enters a region it had skipped earlier.
        self.skipped.remove(&node.id);
        if !self.completed.contains(&node.id) {
            self.completed.push(node.id.clone());
        }
        self.push_activity(node, "completed", summary);
        let Some(header) = self.loop_stack.last().cloned() else {
            return;
        };
        if self
            .compiled
            .loops
            .get(&header)
            .is_some_and(|region| region.region.contains(&node.id))
            && let Some(frame) = self.loop_frames.get_mut(&header)
        {
            frame.completed_this_iteration.push(node.id.clone());
        }
    }

    fn activate_loop_route(&mut self, region: &CompiledLoopV1, route: LoopRouteV1) {
        let chosen = match route {
            LoopRouteV1::Body => region.body_edge,
            LoopRouteV1::Exit => region.exit_edge,
            LoopRouteV1::Fallback => region.fallback_edge,
        };
        for candidate in [region.body_edge, region.exit_edge, region.fallback_edge] {
            if candidate == chosen {
                self.active_edges.insert(candidate);
            } else {
                self.active_edges.remove(&candidate);
            }
        }
    }

    /// The frame one node's activity belongs to. The loop header itself reports
    /// the iteration it is currently judging; a node shared by no loop has none.
    fn active_loop_frame(&self, node: &CompiledGraphNodeV1) -> Option<GraphLoopFrameV1> {
        let header = if node.node_type == "loop" {
            self.loop_stack
                .iter()
                .rev()
                .find(|header| *header == &node.id)
                .cloned()?
        } else {
            self.loop_stack.last().cloned()?
        };
        // A header reports the iteration it is judging, which is the first one
        // before any body run has opened a frame.
        let iteration = self
            .loop_frames
            .get(&header)
            .map_or(1, |frame| frame.iteration);
        let maximum_iterations = self
            .compiled
            .loops
            .get(&header)
            .and_then(|region| region.maximum_iterations);
        Some(GraphLoopFrameV1 {
            header_id: header,
            iteration,
            maximum_iterations,
        })
    }

    /// The iteration the running node belongs to, when it runs inside a loop.
    fn active_iteration(&self) -> Option<u32> {
        let header = self.loop_stack.last()?;
        self.loop_frames.get(header).map(|frame| frame.iteration)
    }

    /// The active iterations in outermost-first order, for durable resume.
    fn persisted_loop_frames(&self) -> Vec<LoopFrameStateV1> {
        self.loop_stack
            .iter()
            .filter_map(|header| self.loop_frames.get(header).cloned())
            .collect()
    }

    fn pending_for_tool_approval(
        &self,
        approval: GraphApprovalRequestV1,
        suspension: AgentLoopSuspensionV1,
    ) -> GraphPassOutcomeV1 {
        let pending_state = PendingGraphPassStateV1 {
            schema_version: 1,
            decision_id: approval.decision_id.clone(),
            invocation_id: self.outer_invocation_id.to_string(),
            request_id: self.request_id.to_owned(),
            chat_id: self.chat_id.to_owned(),
            run_id: self.run_id.to_owned(),
            values: self.values.clone(),
            completed: self.completed.clone(),
            active_edges: Some(self.active_edges.clone()),
            pending_node_id: suspension.node_id.clone(),
            title: approval.title.clone(),
            message: approval.message.clone(),
            agent_loop: Some(suspension),
            reasoning_body: None,
            reasoning_category: None,
            conversation: self.conversation.clone(),
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            legacy_run_activity: Vec::new(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
            timeout_recoveries: self.timeout_recoveries,
            loop_frames: self.persisted_loop_frames(),
        };
        // A question is the same suspension with a different reason, so the
        // pass reports exactly one pending decision either way.
        let status = if approval.question.is_some() {
            GraphPassStatusV1::AwaitingAnswer
        } else {
            GraphPassStatusV1::AwaitingApproval
        };
        GraphPassOutcomeV1 {
            status,
            assistant_text: None,
            error: None,
            approval: Some(approval),
            pending_state: Some(pending_state),
            stopped_state: None,
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
        }
    }

    fn execute_node(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        match node.node_type.as_str() {
            "input" => {
                let latest = self
                    .conversation
                    .iter()
                    .rev()
                    .find(|message| message.role == "user")
                    .map(|message| message.content.clone())
                    .unwrap_or_default();
                Ok(Value::String(latest))
            }
            "parallel" => Ok(self.incoming_value(&node.id)),
            "condition" => {
                let input = self.incoming_value(&node.id);
                let predicate = node
                    .configuration
                    .get("predicate")
                    .cloned()
                    .unwrap_or_else(|| json!({"kind": "always"}));
                let result = evaluate_predicate(&predicate, &input).map_err(|error| {
                    format!("condition node '{}' predicate failed: {error}", node.id)
                })?;
                let route = if result { "true" } else { "false" };
                for (index, edge) in self.compiled.edges.iter().enumerate() {
                    if edge.source == node.id {
                        let active = edge.route.as_deref() == Some(route);
                        if active {
                            self.active_edges.insert(index);
                        } else {
                            self.active_edges.remove(&index);
                        }
                    }
                }
                Ok(input)
            }
            "model_call" => self.run_model_call(node, cancellation),
            "agent" => self.run_agent(node, cancellation),
            "tool" => self.run_tool_node(node, cancellation),
            "external_agent" => self.run_external_agent_node(node, cancellation),
            "approval" => Err(format!(
                "approval node '{}' requires an explicit decision",
                node.id
            )),
            "output" => {
                let text = value_text(&self.incoming_value(&node.id));
                self.final_text = Some(text.clone());
                Ok(Value::String(text))
            }
            "wait" | "completion" => Ok(self.incoming_value(&node.id)),
            other => Err(format!("node '{}' has unsupported type '{other}'", node.id)),
        }
    }

    fn ready(&self, node_id: &str) -> bool {
        let incoming: Vec<usize> = self
            .compiled
            .edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| edge.target == node_id)
            .map(|(index, _)| index)
            .collect();
        if incoming.is_empty() {
            return node_id == self.compiled.entry_node_id;
        }
        let mut any_active = false;
        for index in incoming {
            let edge = &self.compiled.edges[index];
            if !self.active_edges.contains(&index) {
                continue;
            }
            if self.skipped.contains(&edge.source) {
                // A branch that was not taken activates no transition and must
                // not block a successor the taken branch already reached.
                continue;
            }
            any_active = true;
            if !self.executed.contains(&edge.source) {
                return false;
            }
        }
        any_active
    }

    fn push_activity(&mut self, node: &CompiledGraphNodeV1, status: &str, summary: &str) {
        let input = (status == "started").then(|| self.node_input(node));
        let output = match status {
            "completed" => self.values.get(&node.id).cloned(),
            "failed" => Some(Value::String(summary.to_owned())),
            _ => None,
        };
        let activity = GraphNodeActivityV1 {
            node_id: node.id.clone(),
            node_type: node.node_type.clone(),
            label: node.label.clone(),
            status: status.to_owned(),
            summary: summary.to_owned(),
            input,
            output,
            loop_frame: self.active_loop_frame(node),
        };
        if let Some(observer) = self.activity_observer {
            observer(&activity);
        }
        self.activity.push(activity);
    }

    fn node_input(&self, node: &CompiledGraphNodeV1) -> Value {
        if node.node_type == "input" {
            return self
                .conversation
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .map(|message| Value::String(message.content.clone()))
                .unwrap_or(Value::Null);
        }
        self.incoming_value(&node.id)
    }

    fn incoming_value(&self, node_id: &str) -> Value {
        carried_value(
            &self.compiled.edges,
            &self.active_edges,
            &self.executed,
            &self.values,
            node_id,
        )
    }

    /// Direct input-node text is already present in the frozen conversation.
    /// Only outputs from intervening graph steps become additional Agent
    /// context, preventing the user message from being duplicated.
    fn incoming_agent_context(&self, node_id: &str) -> Value {
        for (index, edge) in self.compiled.edges.iter().enumerate() {
            if edge.target != node_id
                || !self.active_edges.contains(&index)
                || !self.executed.contains(&edge.source)
            {
                continue;
            }
            let source_is_input = self
                .compiled
                .nodes
                .iter()
                .any(|node| node.id == edge.source && node.node_type == "input");
            if source_is_input {
                return Value::Null;
            }
            return self
                .values
                .get(&edge.source)
                .cloned()
                .unwrap_or(Value::Null);
        }
        Value::Null
    }

    fn run_agent(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        let outer = instruction_agent_outer(
            self.outer_invocation_id,
            node,
            self.tool_authority.legacy_context_identity()
                && node
                    .tool_bindings
                    .iter()
                    .any(|binding| binding.is_callable()),
            self.active_iteration(),
        );
        let contract =
            crate::runtime::output_contract::agent_contract_from_configuration(
                node.configuration.get("outputContract"),
            )
            .map_err(|error| {
                format!(
                    "agent node '{}' has an invalid outputContract: {error}",
                    node.id
                )
            })?;
        let (model_binding_id, model_version_hash) = self.model_route_for(node);
        let fresh = context::fresh_context(node);
        let (messages, initial_context) = if fresh {
            (
                context::fresh_agent_messages(node, &self.incoming_value(&node.id)),
                Vec::new(),
            )
        } else {
            let messages = context::agent_messages(
                node,
                &self.conversation,
                self.tool_authority.project_context(),
            );
            let mut initial_context =
                context::agent_turn_context(value_text(&self.incoming_agent_context(&node.id)));
            if self.steered_node.as_deref() == Some(node.id.as_str())
                && let Some(reason) = self.stopped_agent_malformed_call.take()
            {
                initial_context.push(aworkit_capability_host::ModelToolContextV1 {
                    role: Some("user".into()),
                    content: format!(
                        "Aworkit record from the previous stopped response. The provider returned a \
                         malformed tool call ({reason}). No tools from the rejected response ran."
                    ),
                    ..Default::default()
                });
            }
            (messages, initial_context)
        };
        let context = json!({"messages": messages});
        let definitions = node
            .tool_bindings
            .iter()
            .filter(|binding| binding.is_callable())
            .map(StoredFileToolBindingV1::definition)
            .collect::<Vec<_>>();
        let parameters = node_model_parameters(&node.configuration);
        if definitions.is_empty() {
            // An Agent node without tools cannot be ended by a provider that
            // returns nothing either: the empty turn is reported and asked
            // again, and only the model's own final answer ends the node.
            let plan = ModelResolutionPlanV1 {
                candidates: vec![ModelCandidateV1 {
                    binding_id: model_binding_id.clone(),
                    version_hash: model_version_hash.clone(),
                }],
                maximum_input_bytes: MAXIMUM_PROVIDER_REQUEST_BYTES,
                maximum_output_bytes: MAXIMUM_NODE_OUTPUT_BYTES,
            };
            let agent = agent_context(node);
            let mut retry_notice: Option<String> = None;
            let mut empty_turns = 0_u32;
            let mut repairs_used: u32 = 0;
            loop {
                let turn = match self.execute_text_turn(
                    &outer,
                    &plan,
                    ModelRequestV1 {
                        input: context.clone(),
                        parameters: parameters.clone(),
                    },
                    Some(&agent),
                    &initial_context,
                    retry_notice.as_deref(),
                    fresh,
                    cancellation,
                ) {
                    Ok(evidence) => project_model_events(&evidence.events),
                    Err(error) => {
                        return Err(format!("agent node '{}' failed: {error}", node.id));
                    }
                };
                self.input_units = self.input_units.saturating_add(turn.input_tokens);
                self.output_units = self.output_units.saturating_add(turn.output_tokens);
                self.cache_units.add(turn.cache);
                if !turn.assistant_text.trim().is_empty() {
                    if let Some(contract) = &contract {
                        match contract.parse_output(turn.assistant_text.trim()) {
                            Ok(value) => return Ok(value),
                            Err(error)
                                if repairs_used
                                    < crate::runtime::output_contract::MAXIMUM_CONTRACT_REPAIR_ATTEMPTS =>
                            {
                                repairs_used = repairs_used.saturating_add(1);
                                retry_notice = Some(contract.repair_notice(&error));
                                continue;
                            }
                            Err(error) => {
                                return Err(format!(
                                    "agent node '{}' {}",
                                    node.id,
                                    contract.exhausted_message(&error)
                                ));
                            }
                        }
                    }
                    return Ok(Value::String(turn.assistant_text));
                }
                empty_turns = empty_turns.saturating_add(1);
                retry_notice = Some(
                    crate::runtime::model_tool_loop::empty_turn::EmptyTurnV1 {
                        turn: empty_turns,
                        output_tokens: turn.output_tokens,
                    }
                    .notice(),
                );
            }
        }
        match execute_model_tool_loop_approval_v1(
            self.gateway,
            ModelToolLoopRequestV1 {
                agent_context: Some(agent_context(node)),
                outer_invocation_id: &outer,
                input: context,
                initial_context,
                initial_exchanges: Vec::new(),
                parameters,
                definitions,
                binding_id: model_binding_id,
                binding_version_hash: model_version_hash,
                maximum_input_bytes: MAXIMUM_PROVIDER_REQUEST_BYTES,
                maximum_output_bytes: MAXIMUM_NODE_OUTPUT_BYTES,
                maximum_tool_output_bytes: self.budget.maximum_tool_output_bytes,
                maximum_timeout_recoveries: self
                    .budget
                    .maximum_timeout_recoveries
                    .saturating_sub(self.timeout_recoveries),
                output_contract: contract.clone(),
            },
            self.tool_authority,
            cancellation,
        ) {
            Ok(ModelToolLoopRunV1::Completed(completed)) => {
                self.attempted_model_turns = self
                    .attempted_model_turns
                    .saturating_add(completed.attempted_model_turns);
                self.settled_tool_calls = self
                    .settled_tool_calls
                    .saturating_add(completed.settled_tool_calls);
                self.input_units = self.input_units.saturating_add(completed.input_tokens);
                self.output_units = self.output_units.saturating_add(completed.output_tokens);
                self.cache_units.merge(completed.cache_totals());
                self.timeout_recoveries = self
                    .timeout_recoveries
                    .saturating_add(completed.timeout_recoveries);
                self.exchanges.extend(completed.exchanges);
                self.tool_activity.extend(completed.activities);
                match &contract {
                    Some(contract) => contract
                        .parse_output(&completed.assistant_text)
                        .map_err(|error| {
                            format!(
                                "agent node '{}' {}",
                                node.id,
                                contract.violation_message(&error)
                            )
                        }),
                    None => Ok(Value::String(completed.assistant_text)),
                }
            }
            Ok(ModelToolLoopRunV1::Suspended { challenge, pending }) => {
                self.timeout_recoveries = self
                    .timeout_recoveries
                    .saturating_add(pending.timeout_recoveries);
                let approval = tool_approval_request(&challenge, &node.id);
                self.pending_tool_approval = Some((
                    approval,
                    AgentLoopSuspensionV1 {
                        node_id: node.id.clone(),
                        pending,
                    },
                ));
                // The caller inspects pending_tool_approval before using this
                // placeholder value.
                Ok(Value::Null)
            }
            Err(failure) => {
                self.stopped_agent_malformed_call =
                    failure.malformed_call_reason.map(str::to_owned);
                self.attempted_model_turns = self
                    .attempted_model_turns
                    .saturating_add(failure.attempted_model_turns);
                self.settled_tool_calls = self
                    .settled_tool_calls
                    .saturating_add(failure.settled_tool_calls);
                self.input_units = self.input_units.saturating_add(failure.input_tokens);
                self.output_units = self.output_units.saturating_add(failure.output_tokens);
                self.cache_units.merge(failure.cache_totals());
                self.exchanges.extend(failure.exchanges);
                self.tool_activity.extend(failure.activities);
                Err(format!(
                    "agent node '{}' failed: {}",
                    node.id, failure.error
                ))
            }
        }
    }

    fn execute_text_turn(
        &mut self,
        context_outer: &StableId,
        plan: &ModelResolutionPlanV1,
        mut request: ModelRequestV1,
        agent: Option<&AgentContextV1>,
        initial_context: &[aworkit_capability_host::ModelToolContextV1],
        retry_notice: Option<&str>,
        fresh_context: bool,
        cancellation: &CancellationToken,
    ) -> Result<ModelDispatchEvidenceV1, ProviderError> {
        let mut context = super::context_inspection::ContextDocument::from_input(&request.input)
            .map_err(ProviderError::Failed)?
            .request();
        context.context_messages.extend_from_slice(initial_context);
        context.parameters = request.parameters.clone();
        context.retry_notice = retry_notice.map(str::to_owned);
        let preparation = if fresh_context {
            // A fresh-context node never restores Chat context, project context,
            // saved edits or automatic instructions.
            super::compaction::Preparation::default()
        } else {
            match self.tool_authority.manage_model_context(
                self.gateway,
                plan,
                context_outer,
                0,
                agent,
                &mut context,
                cancellation,
                super::compaction::Trigger::Pressure,
            ) {
                Ok(preparation) => preparation,
                Err(error) => {
                    // Context preparation owns no termination: report it and send the
                    // frozen request as it stands.
                    append_context_condition(&mut context.retry_notice, &error);
                    super::compaction::Preparation::default()
                }
            }
        };
        self.input_units = self.input_units.saturating_add(preparation.input_tokens);
        self.output_units = self.output_units.saturating_add(preparation.output_tokens);
        // An auxiliary compaction request the provider rejected, and any context
        // condition, is reported to the model on this turn; neither proves the
        // acting request fails, so neither ends the Agent node.
        let mut compaction_notice = preparation
            .provider_error
            .as_ref()
            .map(|error| provider_recovery_notice(error).unwrap_or_else(|| error.to_string()));
        if let Some(error) = preparation.error {
            append_context_condition(&mut compaction_notice, &error);
        }
        if !context.exchanges.is_empty() || !context.tools.is_empty() {
            return Err(ProviderError::Failed(
                "A text-only node cannot accept tool exchanges.".into(),
            ));
        }
        let mut recorded_context = context.clone();
        if let Some(notice) = compaction_notice {
            recorded_context.retry_notice = Some(match recorded_context.retry_notice.take() {
                Some(existing) => format!("{existing}\n\n{notice}"),
                None => notice,
            });
        }
        let mut overflow_retries = 0;
        loop {
            let mut context = recorded_context.clone();
            if !context.context_messages.is_empty() {
                context.input = context.projected_input()?;
                let messages = context
                    .input
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .ok_or(ProviderError::InvalidPlan)?;
                messages.extend(
                    context
                        .context_messages
                        .iter()
                        .filter(|c| c.after_input_messages.is_none())
                        .map(|c| c.message()),
                );
            }
            if let Some(notice) = context.retry_notice {
                context.input["messages"]
                    .as_array_mut()
                    .ok_or(ProviderError::InvalidPlan)?
                    .push(json!({"role":"user","content":notice}));
            }
            request.input = context.input;
            if !fresh_context {
                self.tool_authority
                    .record_text_context(&request.input, &recorded_context);
            }
            self.attempted_model_turns = self.attempted_model_turns.saturating_add(1);
            match self
                .gateway
                .execute_cancellable(plan, &request, cancellation)
            {
                Err(error)
                    if is_context_overflow(&error)
                        && overflow_retries < preparation.max_overflow_retries =>
                {
                    let recovery = if fresh_context {
                        super::compaction::Preparation::default()
                    } else {
                        match self.tool_authority.manage_model_context(
                            self.gateway,
                            plan,
                            context_outer,
                            0,
                            agent,
                            &mut recorded_context,
                            cancellation,
                            super::compaction::Trigger::ContextOverflow,
                        ) {
                            Ok(recovery) => recovery,
                            Err(error) => {
                                append_context_condition(
                                    &mut recorded_context.retry_notice,
                                    &error,
                                );
                                super::compaction::Preparation::default()
                            }
                        }
                    };
                    self.input_units = self.input_units.saturating_add(recovery.input_tokens);
                    self.output_units = self.output_units.saturating_add(recovery.output_tokens);
                    if let Some(error) = recovery.error {
                        append_context_condition(&mut recorded_context.retry_notice, &error);
                    }
                    if cancellation.is_cancelled() {
                        return Err(ProviderError::Cancelled);
                    }
                    if !recovery.changed {
                        // The selection is already as small as the authority can
                        // make it. Report the condition to the model; a context
                        // condition never ends the node, however often it repeats.
                        self.text_error_recoveries = self.text_error_recoveries.saturating_add(1);
                        let mut recovery_notice =
                            provider_recovery_notice(&error).unwrap_or_else(|| error.to_string());
                        if self.text_error_recoveries > MAXIMUM_TEXT_ERROR_RECOVERIES {
                            recovery_notice.push_str(&format!(
                                "\n\nThis condition has repeated {} times. Continue with a different \
                                 next step, or tell the user plainly what is blocking.",
                                self.text_error_recoveries
                            ));
                        }
                        recorded_context.retry_notice = Some(match retry_notice {
                            Some(notice) => format!("{notice}\n\n{recovery_notice}"),
                            None => recovery_notice,
                        });
                        continue;
                    }
                    overflow_retries += 1;
                }
                Err(error) if provider_recovery_notice(&error).is_some() => {
                    self.text_error_recoveries = self.text_error_recoveries.saturating_add(1);
                    let mut recovery_notice =
                        provider_recovery_notice(&error).expect("recoverable error");
                    if self.text_error_recoveries > MAXIMUM_TEXT_ERROR_RECOVERIES {
                        recovery_notice.push_str(&format!(
                            "\n\nThis failure has repeated {} times. Continue with a different next \
                             step, or tell the user plainly what is blocking.",
                            self.text_error_recoveries
                        ));
                    }
                    recorded_context.retry_notice = Some(match retry_notice {
                        Some(notice) => format!("{notice}\n\n{recovery_notice}"),
                        None => recovery_notice,
                    });
                }
                Ok(evidence) => {
                    let output = project_model_events(&evidence.events);
                    // Usage accounting is telemetry: a failure to record it never
                    // ends the node.
                    let _ = self.tool_authority.record_context_usage(
                        context_outer,
                        agent,
                        &recorded_context,
                        output.input_tokens,
                        output.output_tokens,
                        super::compaction::text_tokens(&output.assistant_text) + 8,
                    );
                    return Ok(evidence);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Resumes a tool-approval suspension inside the agent node: the exact
    /// original call is settled with the decision and the loop continues.
    fn resume_agent_after_approval(
        &mut self,
        node: &CompiledGraphNodeV1,
        pending: &ModelToolLoopPendingV1,
        approved: bool,
        cancellation: &CancellationToken,
    ) -> AgentResumeOutcomeV1 {
        let outer = instruction_agent_outer(
            self.outer_invocation_id,
            node,
            self.tool_authority.legacy_context_identity(),
            self.active_iteration(),
        );
        let contract =
            match crate::runtime::output_contract::agent_contract_from_configuration(
                node.configuration.get("outputContract"),
            ) {
                Ok(contract) => contract,
                Err(error) => {
                    return AgentResumeOutcomeV1::Failed(format!(
                        "agent node '{}' has an invalid outputContract: {error}",
                        node.id
                    ));
                }
            };
        let (model_binding_id, model_version_hash) = self.model_route_for(node);
        let fresh = context::fresh_context(node);
        let (messages, initial_context) = if fresh {
            (
                context::fresh_agent_messages(node, &self.incoming_value(&node.id)),
                Vec::new(),
            )
        } else {
            (
                context::agent_messages(
                    node,
                    &self.conversation,
                    self.tool_authority.project_context(),
                ),
                context::agent_turn_context(value_text(
                    &self.incoming_agent_context(&node.id),
                )),
            )
        };
        let context = json!({"messages": messages});
        let definitions = node
            .tool_bindings
            .iter()
            .filter(|binding| binding.is_callable())
            .map(StoredFileToolBindingV1::definition)
            .collect::<Vec<_>>();
        let request = ModelToolLoopRequestV1 {
            agent_context: Some(agent_context(node)),
            outer_invocation_id: &outer,
            input: context,
            initial_context,
            initial_exchanges: Vec::new(),
            parameters: node_model_parameters(&node.configuration),
            definitions,
            binding_id: model_binding_id,
            binding_version_hash: model_version_hash,
            maximum_input_bytes: MAXIMUM_PROVIDER_REQUEST_BYTES,
            maximum_output_bytes: MAXIMUM_NODE_OUTPUT_BYTES,
            maximum_tool_output_bytes: self.budget.maximum_tool_output_bytes,
            maximum_timeout_recoveries: self
                .budget
                .maximum_timeout_recoveries
                .saturating_sub(self.timeout_recoveries),
            output_contract: contract.clone(),
        };
        match resume_model_tool_loop_v1(
            self.gateway,
            request,
            self.tool_authority,
            pending,
            approved,
            self.now_epoch_millis,
            cancellation,
        ) {
            Ok(ModelToolLoopRunV1::Completed(completed)) => {
                self.attempted_model_turns = self
                    .attempted_model_turns
                    .saturating_add(completed.attempted_model_turns);
                self.settled_tool_calls = self
                    .settled_tool_calls
                    .saturating_add(completed.settled_tool_calls);
                self.input_units = self.input_units.saturating_add(completed.input_tokens);
                self.output_units = self.output_units.saturating_add(completed.output_tokens);
                self.cache_units.merge(completed.cache_totals());
                self.timeout_recoveries = self
                    .timeout_recoveries
                    .saturating_add(completed.timeout_recoveries);
                self.exchanges.extend(completed.exchanges);
                self.tool_activity.extend(completed.activities);
                match &contract {
                    Some(contract) => match contract.parse_output(&completed.assistant_text) {
                        Ok(value) => AgentResumeOutcomeV1::Value(value),
                        Err(error) => AgentResumeOutcomeV1::Failed(format!(
                            "agent node '{}' {}",
                            node.id,
                            contract.violation_message(&error)
                        )),
                    },
                    None => AgentResumeOutcomeV1::Value(Value::String(completed.assistant_text)),
                }
            }
            Ok(ModelToolLoopRunV1::Suspended { challenge, pending }) => {
                self.timeout_recoveries = self
                    .timeout_recoveries
                    .saturating_add(pending.timeout_recoveries);
                let approval = tool_approval_request(&challenge, &node.id);
                AgentResumeOutcomeV1::Suspended(
                    approval,
                    AgentLoopSuspensionV1 {
                        node_id: node.id.clone(),
                        pending,
                    },
                )
            }
            Err(failure) => {
                self.stopped_agent_malformed_call =
                    failure.malformed_call_reason.map(str::to_owned);
                self.attempted_model_turns = self
                    .attempted_model_turns
                    .saturating_add(failure.attempted_model_turns);
                self.settled_tool_calls = self
                    .settled_tool_calls
                    .saturating_add(failure.settled_tool_calls);
                self.input_units = self.input_units.saturating_add(failure.input_tokens);
                self.output_units = self.output_units.saturating_add(failure.output_tokens);
                self.cache_units.merge(failure.cache_totals());
                self.exchanges.extend(failure.exchanges);
                self.tool_activity.extend(failure.activities);
                AgentResumeOutcomeV1::Failed(format!(
                    "agent node '{}' failed: {}",
                    node.id, failure.error
                ))
            }
        }
    }

    /// Runs one workflow node as a single unattended external delegation.
    ///
    /// The node reuses the same frozen capability, authority and child-frame
    /// contract the delegation tool uses; its own settings only narrow the
    /// route for this one run.
    fn run_external_agent_node(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        let Some(binding) = node.tool_bindings.first() else {
            return Ok(
                json!({"isError":true,"status":"warning","message":format!("External agent tool '{}' is unavailable; workflow continues", node.configuration["toolId"])}),
            );
        };
        let upstream = value_text(&self.incoming_value(&node.id));
        let instructions = node
            .configuration
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let task = if instructions.trim().is_empty() {
            upstream
        } else if upstream.trim().is_empty() {
            instructions.to_owned()
        } else {
            format!("{instructions}\n\n{upstream}")
        };
        let mut arguments = serde_json::Map::new();
        arguments.insert("task".to_owned(), Value::String(task));
        for key in ["model", "reasoningEffort"] {
            if let Some(value) = node.configuration.get(key).filter(|value| !value.is_null()) {
                arguments.insert(key.to_owned(), value.clone());
            }
        }
        let call = ModelToolCallV1 {
            call_id: format!("{}.external", node.id),
            provider_call_id: None,
            capability_id: binding.capability_id.clone(),
            name: binding.provider_name.clone(),
            arguments: Value::Object(arguments),
            provider_context: None,
        };
        match self
            .tool_authority
            .invoke(self.outer_invocation_id, 0, &call, cancellation)
        {
            Ok(settled) => {
                self.settled_tool_calls = self.settled_tool_calls.saturating_add(1);
                self.tool_activity.push(settled.activity);
                if settled.result.is_error {
                    // A delegation that produced no answer cannot feed the graph:
                    // an Output node would stringify the error envelope and the
                    // Chat would show raw JSON. Fail the node with the product's
                    // own diagnostic instead.
                    return Err(format!(
                        "external agent node '{}' failed: {}",
                        node.id,
                        external_agent_diagnostic(&settled.result.content)
                    ));
                }
                Ok(external_agent_answer(settled.result.content))
            }
            Err(error) => Err(format!("external agent node '{}' failed: {error}", node.id)),
        }
    }

    fn run_tool_node(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        let Some(binding) = node.tool_bindings.first() else {
            return Ok(
                json!({"isError":true,"status":"warning","message":format!("Tool '{}' is unavailable; workflow continues", node.configuration["toolId"])}),
            );
        };
        let upstream = value_text(&self.incoming_value(&node.id));
        let mut arguments = node
            .configuration
            .get("parameters")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for value in arguments.values_mut() {
            if let Value::String(text) = value
                && text.contains("{input}")
            {
                *text = text.replace("{input}", &upstream);
            }
        }
        let call = ModelToolCallV1 {
            call_id: format!("{}.tool", node.id),
            provider_call_id: None,
            capability_id: binding.capability_id.clone(),
            name: binding.provider_name.clone(),
            arguments: Value::Object(arguments),
            provider_context: None,
        };
        match self
            .tool_authority
            .invoke(self.outer_invocation_id, 0, &call, cancellation)
        {
            Ok(settled) => {
                self.settled_tool_calls = self.settled_tool_calls.saturating_add(1);
                self.tool_activity.push(settled.activity);
                Ok(settled.result.content)
            }
            Err(error) => Err(format!("tool node '{}' failed: {error}", node.id)),
        }
    }

    fn pending_approval(&self, node: &CompiledGraphNodeV1) -> GraphPassOutcomeV1 {
        let decision_id = approval_decision_id(
            self.outer_invocation_id,
            &node.id,
            u64::try_from(self.completed.len()).unwrap_or(u64::MAX),
        );
        let plan_review = plan_review_source(
            &self.compiled.edges,
            &self.active_edges,
            &self.executed,
            &self.compiled.nodes,
            &node.id,
        );
        let title = node
            .configuration
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if plan_review.is_some() {
                    "Approve plan".to_owned()
                } else {
                    "Workflow approval required".to_owned()
                }
            });
        let mut message = node
            .configuration
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or("The workflow reached an approval gate. Approve to continue the run.")
            .to_owned();
        // A plan review must show the plan: the reviewer decides on the content
        // the next node will receive, so the carried plan is part of the gate.
        if plan_review.is_some() {
            let summary = approval_value_summary(&self.incoming_value(&node.id));
            if !summary.trim().is_empty() {
                message.push_str("\n\n");
                message.push_str(&truncate_utf8(summary, MAXIMUM_APPROVAL_CARRIED_BYTES));
            }
        }
        let approval = GraphApprovalRequestV1 {
            question: None,
            filesystem: None,
            project_scope: None,
            decision_id: decision_id.clone(),
            node_id: node.id.clone(),
            title: title.clone(),
            message: message.clone(),
        };
        let pending_state = PendingGraphPassStateV1 {
            schema_version: 1,
            decision_id,
            invocation_id: self.outer_invocation_id.to_string(),
            request_id: self.request_id.to_owned(),
            chat_id: self.chat_id.to_owned(),
            run_id: self.run_id.to_owned(),
            values: self.values.clone(),
            completed: self.completed.clone(),
            active_edges: Some(self.active_edges.clone()),
            pending_node_id: node.id.clone(),
            title,
            message,
            agent_loop: None,
            reasoning_body: None,
            reasoning_category: None,
            conversation: self.conversation.clone(),
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            legacy_run_activity: Vec::new(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
            timeout_recoveries: self.timeout_recoveries,
            loop_frames: self.persisted_loop_frames(),
        };
        GraphPassOutcomeV1 {
            status: GraphPassStatusV1::AwaitingApproval,
            assistant_text: None,
            error: None,
            approval: Some(approval),
            pending_state: Some(pending_state),
            stopped_state: None,
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
        }
    }

    fn failed_outcome(&self, error: String) -> GraphPassOutcomeV1 {
        GraphPassOutcomeV1 {
            status: GraphPassStatusV1::Failed,
            assistant_text: None,
            error: Some(error),
            approval: None,
            pending_state: None,
            stopped_state: None,
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
        }
    }

    fn succeeded_outcome(&self) -> GraphPassOutcomeV1 {
        GraphPassOutcomeV1 {
            status: GraphPassStatusV1::Succeeded,
            assistant_text: self.final_text.clone(),
            error: None,
            approval: None,
            pending_state: None,
            stopped_state: None,
            activity: self.activity.clone(),
            tool_activity: self.tool_activity.clone(),
            exchanges: self.exchanges.clone(),
            input_units: self.input_units,
            output_units: self.output_units,
            cached_input_units: self.cache_units.cached_input_tokens,
            uncached_input_units: self.cache_units.cache_miss_input_tokens,
            attempted_model_turns: self.attempted_model_turns,
            settled_tool_calls: self.settled_tool_calls,
        }
    }
}

/// Executes one graph pass while projecting each node transition as it occurs.
/// Approval gates and PerInvocation tool approvals suspend with a durable
/// prefix; callers persist `pending_state`, then resume with `pending` plus
/// `approval_decision`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_graph_pass_observed(
    compiled: &CompiledGraphPassV1,
    conversation: &[WorkflowMessageV1],
    budget: GraphPassBudgetV1,
    gateway: &FrozenModelGateway,
    tool_authority: &dyn ModelToolInvocationPortV1,
    outer_invocation_id: &StableId,
    request_id: &str,
    chat_id: &str,
    run_id: &str,
    model_binding_id: &str,
    model_version_hash: &str,
    now_epoch_millis: u64,
    deadline_epoch_millis: u64,
    pending: Option<&PendingGraphPassStateV1>,
    approval_decision: Option<bool>,
    stopped: Option<&StoppedGraphPassV1>,
    cancellation: &CancellationToken,
    activity_observer: Option<&dyn Fn(&GraphNodeActivityV1)>,
) -> GraphPassOutcomeV1 {
    execute_graph_pass_with_checkpoints(
        compiled,
        conversation,
        budget,
        gateway,
        tool_authority,
        outer_invocation_id,
        request_id,
        chat_id,
        run_id,
        model_binding_id,
        model_version_hash,
        now_epoch_millis,
        deadline_epoch_millis,
        pending,
        approval_decision,
        stopped,
        cancellation,
        activity_observer,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_graph_pass_with_checkpoints(
    compiled: &CompiledGraphPassV1,
    conversation: &[WorkflowMessageV1],
    budget: GraphPassBudgetV1,
    gateway: &FrozenModelGateway,
    tool_authority: &dyn ModelToolInvocationPortV1,
    outer_invocation_id: &StableId,
    request_id: &str,
    chat_id: &str,
    run_id: &str,
    model_binding_id: &str,
    model_version_hash: &str,
    now_epoch_millis: u64,
    _deadline_epoch_millis: u64,
    pending: Option<&PendingGraphPassStateV1>,
    approval_decision: Option<bool>,
    stopped: Option<&StoppedGraphPassV1>,
    cancellation: &CancellationToken,
    activity_observer: Option<&dyn Fn(&GraphNodeActivityV1)>,
    checkpoint_observer: Option<&dyn Fn(&StoppedGraphPassV1)>,
) -> GraphPassOutcomeV1 {
    let machine = PassMachine {
        compiled,
        gateway,
        tool_authority,
        outer_invocation_id,
        request_id,
        chat_id,
        run_id,
        model_binding_id,
        model_version_hash,
        budget,
        now_epoch_millis,
        conversation: conversation.to_vec(),
        values: BTreeMap::new(),
        completed: Vec::new(),
        executed: BTreeSet::new(),
        skipped: BTreeSet::new(),
        // A feedback edge is a declarative region boundary, never a runnable
        // transition: the header drives its own iterations, and excluding it
        // keeps the header ready before its region has run.
        active_edges: (0..compiled.edges.len())
            .filter(|index| {
                !compiled
                    .loops
                    .values()
                    .any(|region| region.feedback_edge == *index)
            })
            .collect(),
        activity: Vec::new(),
        tool_activity: Vec::new(),
        exchanges: Vec::new(),
        input_units: 0,
        output_units: 0,
        cache_units: ModelCacheTotalsV1::default(),
        attempted_model_turns: 0,
        settled_tool_calls: 0,
        timeout_recoveries: 0,
        text_error_recoveries: 0,
        final_text: None,
        pending_tool_approval: None,
        resume_agent_suspension: None,
        steered_node: None,
        stopped_agent_malformed_call: None,
        activity_observer,
        checkpoint_observer,
        // A suspended pass resumes the iterations it was inside.
        loop_frames: pending
            .map(|pending| {
                pending
                    .loop_frames
                    .iter()
                    .map(|frame| (frame.header_id.clone(), frame.clone()))
                    .collect()
            })
            .unwrap_or_default(),
        loop_stack: pending
            .map(|pending| {
                pending
                    .loop_frames
                    .iter()
                    .map(|frame| frame.header_id.clone())
                    .collect()
            })
            .unwrap_or_default(),
        approval_decision,
    };
    machine.run(pending, approval_decision, stopped, cancellation)
}

/// Extracts the closed request overrides owned by a model-consuming workflow
/// node. Null means "inherit the concrete model default" and is omitted.
fn node_model_parameters(configuration: &Value) -> BTreeMap<String, Value> {
    ["reasoningEffort", "enableThinking"]
        .into_iter()
        .filter_map(|key| {
            configuration
                .get(key)
                .filter(|value| !value.is_null())
                .cloned()
                .map(|value| (key.to_owned(), value))
        })
        .collect()
}

enum AgentResumeOutcomeV1 {
    Value(Value),
    Suspended(GraphApprovalRequestV1, AgentLoopSuspensionV1),
    Failed(String),
}

fn tool_approval_request(
    challenge: &ToolApprovalChallengeV1,
    node_id: &str,
) -> GraphApprovalRequestV1 {
    GraphApprovalRequestV1 {
        filesystem: challenge.filesystem.clone(),
        project_scope: challenge.project_scope.clone(),
        question: challenge.question.clone(),
        decision_id: challenge.decision_id.clone(),
        node_id: node_id.to_owned(),
        title: if challenge.title.trim().is_empty() {
            format!("Allow tool {}?", challenge.capability_id)
        } else {
            challenge.title.clone()
        },
        message: challenge.summary.clone(),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// The value one external delegation hands to the rest of the graph.
///
/// A completed delegation settles as its product's final answer, so a
/// downstream Output node renders the review itself rather than the tool
/// envelope that carried it (`{childId, answer, notice?}`), which belongs to
/// Aworkit's own record. A result without an answer keeps its envelope, so a
/// failure diagnostic still reaches whatever reads it next.
fn external_agent_answer(content: Value) -> Value {
    match content.get("answer").and_then(Value::as_str) {
        Some(answer) => Value::String(answer.to_owned()),
        None => content,
    }
}

/// The human-readable reason one delegation produced no answer.
///
/// The tool settles a failed delegation as an error result whose content is the
/// product's own bounded diagnostic.
fn external_agent_diagnostic(content: &Value) -> String {
    content
        .get("error")
        .and_then(Value::as_str)
        .map_or_else(|| value_text(content), str::to_owned)
}

/// How much of a reviewed plan an approval challenge shows. The frozen plan
/// contract already bounds each field, so this only protects the challenge.
const MAXIMUM_APPROVAL_CARRIED_BYTES: usize = 16 * 1024;

/// Whether the active transition into a node comes from a plan model call.
fn plan_review_source<'a>(
    edges: &[CompiledGraphEdgeV1],
    active_edges: &BTreeSet<usize>,
    executed: &BTreeSet<String>,
    nodes: &'a [CompiledGraphNodeV1],
    node_id: &str,
) -> Option<&'a CompiledGraphNodeV1> {
    for (index, edge) in edges.iter().enumerate() {
        if edge.target == node_id
            && active_edges.contains(&index)
            && executed.contains(&edge.source)
        {
            let source = nodes.iter().find(|node| node.id == edge.source)?;
            let is_plan = source.node_type == "model_call"
                && source
                    .configuration
                    .get("outputContract")
                    .and_then(Value::as_str)
                    == Some("plan");
            return is_plan.then_some(source);
        }
    }
    None
}

/// Formats the value a gate asks the user to approve. A structured plan is
/// rendered as readable lines so the reviewer sees the objective, open
/// questions, evidence and planned actions; any other value falls back to its
/// ordinary text form.
fn approval_value_summary(value: &Value) -> String {
    let Some(object) = value.as_object() else {
        return value_text(value);
    };
    let is_plan = ["goal", "openQuestions", "evidenceNeeded", "toolOrder"]
        .iter()
        .any(|key| object.contains_key(*key));
    if !is_plan {
        return value_text(value);
    }
    let mut lines = Vec::new();
    if let Some(goal) = object.get("goal").and_then(Value::as_str) {
        lines.push(format!("Goal: {goal}"));
    }
    for (label, key) in [
        ("Open questions", "openQuestions"),
        ("Evidence needed", "evidenceNeeded"),
        ("Planned actions", "toolOrder"),
    ] {
        let items = object
            .get(key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty());
        let Some(items) = items else { continue };
        lines.push(format!("{label}:"));
        for item in items.iter().filter_map(Value::as_str) {
            lines.push(format!("  - {item}"));
        }
    }
    if lines.is_empty() {
        value_text(value)
    } else {
        lines.join("\n")
    }
}

fn truncate_utf8(mut value: String, maximum_bytes: usize) -> String {
    while value.len() > maximum_bytes {
        let mut boundary = maximum_bytes;
        while !value.is_char_boundary(boundary) {
            boundary -= 1;
        }
        value.truncate(boundary);
        value.push('…');
        if value.len() <= maximum_bytes {
            break;
        }
        value.pop();
    }
    value
}

fn approval_decision_id(invocation_id: &StableId, node_id: &str, ordinal: u64) -> String {
    let digest = Sha256::digest(
        serde_json::to_vec(&(invocation_id.as_str(), node_id, ordinal)).unwrap_or_default(),
    );
    format!("approval.{}", hex(&digest)[..40].to_owned())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn evaluate_predicate(predicate: &Value, input: &Value) -> Result<bool, String> {
    evaluate_predicate_at(predicate, input, 0)
}

fn evaluate_predicate_at(predicate: &Value, input: &Value, depth: u32) -> Result<bool, String> {
    if depth > 4 {
        return Err("predicate nesting exceeds 4 levels".to_owned());
    }
    let object = predicate
        .as_object()
        .ok_or_else(|| "predicate must be an object".to_owned())?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "predicate requires a kind".to_owned())?;
    match kind {
        "always" => Ok(true),
        "exists" => {
            let path = object
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "exists predicate requires a path".to_owned())?;
            Ok(!lookup_path(input, path).is_null())
        }
        "eq" | "neq" | "ne" => {
            let expected = object
                .get("value")
                .ok_or_else(|| format!("{kind} predicate requires a value"))?;
            let path = object
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("value");
            let actual = lookup_path(input, path);
            let equal = predicate_values_equal(&actual, expected);
            Ok(if kind == "eq" { equal } else { !equal })
        }
        "gt" | "gte" | "lt" | "lte" => {
            let path = required_predicate_path(kind, object)?;
            let expected = object
                .get("value")
                .filter(|value| value.is_number())
                .ok_or_else(|| format!("{kind} predicate value must be a number"))?;
            let actual = lookup_path(input, path);
            let actual = actual.as_number().ok_or_else(|| {
                format!(
                    "{kind} predicate requires a numeric value at path '{path}', found {}",
                    predicate_value_kind(&actual)
                )
            })?;
            let expected = expected.as_number().expect("checked numeric value");
            let ordering = compare_predicate_numbers(actual, expected).ok_or_else(|| {
                format!("{kind} predicate could not compare numeric values at path '{path}'")
            })?;
            Ok(match kind {
                "gt" => ordering.is_gt(),
                "gte" => ordering.is_ge(),
                "lt" => ordering.is_lt(),
                "lte" => ordering.is_le(),
                _ => unreachable!("numeric predicate kind"),
            })
        }
        "length_eq" | "length_gte" | "length_lte" => {
            let path = required_predicate_path(kind, object)?;
            let expected = object
                .get("value")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    format!("{kind} predicate value must be a non-negative integer")
                })?;
            let actual = lookup_path(input, path);
            let actual = actual.as_array().ok_or_else(|| {
                format!(
                    "{kind} predicate requires an array at path '{path}', found {}",
                    predicate_value_kind(&actual)
                )
            })?;
            let length = actual.len() as u64;
            Ok(match kind {
                "length_eq" => length == expected,
                "length_gte" => length >= expected,
                "length_lte" => length <= expected,
                _ => unreachable!("length predicate kind"),
            })
        }
        "and" | "all" | "or" | "any" => {
            let operands = object
                .get("operands")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("{kind} predicate requires operands"))?;
            if operands.is_empty() || operands.len() > 8 {
                return Err(format!(
                    "{kind} predicate operands must contain 1..=8 items"
                ));
            }
            let conjunction = matches!(kind, "and" | "all");
            for operand in operands {
                let result = evaluate_predicate_at(operand, input, depth + 1)?;
                if conjunction && !result {
                    return Ok(false);
                }
                if !conjunction && result {
                    return Ok(true);
                }
            }
            Ok(conjunction)
        }
        "not" => {
            let operand = object
                .get("operand")
                .ok_or_else(|| "not predicate requires an operand".to_owned())?;
            evaluate_predicate_at(operand, input, depth + 1).map(|result| !result)
        }
        other => Err(format!("unsupported predicate kind '{other}'")),
    }
}

fn required_predicate_path<'a>(
    kind: &str,
    object: &'a serde_json::Map<String, Value>,
) -> Result<&'a str, String> {
    object
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{kind} predicate requires a path"))
}

fn predicate_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compare_predicate_numbers(
    left: &serde_json::Number,
    right: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    if let (Some(left), Some(right)) = (left.as_i64(), right.as_i64()) {
        return Some(left.cmp(&right));
    }
    if let (Some(left), Some(right)) = (left.as_u64(), right.as_u64()) {
        return Some(left.cmp(&right));
    }
    left.as_f64()?.partial_cmp(&right.as_f64()?)
}

/// Whether the value a predicate read equals the value it expects.
///
/// Text that reached the graph from a model or a tool routinely carries
/// surrounding whitespace - a provider that separates its answer from its
/// reasoning answers "\n\nSIMPLE" - and that padding is never part of the value
/// a condition means to compare. Two strings therefore compare trimmed, while
/// every other operand keeps exact equality, so a padded string still never
/// equals a number, a structured value or null.
fn predicate_values_equal(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::String(actual), Value::String(expected)) => actual.trim() == expected.trim(),
        _ => actual == expected,
    }
}

/// Resolves a dotted path like "text.length" inside a JSON value. Arrays index
/// numerically; missing segments yield null. The reserved path "value" selects
/// the whole scalar input so string conditions can compare directly.
fn lookup_path(value: &Value, path: &str) -> Value {
    if path == "value" && !value.is_object() && !value.is_array() {
        return value.clone();
    }
    let mut current = value;
    for segment in path.split('.') {
        if segment.is_empty() {
            continue;
        }
        current = match current {
            Value::Object(fields) => fields.get(segment).unwrap_or(&Value::Null),
            Value::Array(items) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index))
                .unwrap_or(&Value::Null),
            _ => return Value::Null,
        };
    }
    current.clone()
}

fn node_completion_summary(node: &CompiledGraphNodeV1) -> &'static str {
    match node.node_type.as_str() {
        "output" => "Response prepared.",
        "wait" => "Ready for another message.",
        "completion" => "Workflow completed.",
        _ => "settled",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        AgentContextV1, GraphLoopFrameV1, GraphPassBudgetV1, GraphPassOutcomeV1, GraphPassStatusV1,
        LoopFrameStateV1, ModelResolutionPlanV1, ModelToolCallV1, ModelToolInvocationPortV1,
        PendingGraphPassStateV1, WorkflowMessageV1, approval_value_summary, carried_value,
        compile_graph_pass, evaluate_predicate, execute_graph_pass_observed,
        node_completion_summary, node_model_parameters, plan_review_source, topological_order,
        value_text,
    };
    use crate::runtime::graph_pass::{CompiledGraphEdgeV1, CompiledGraphNodeV1};
    use crate::runtime::model_tool_loop::SettledModelToolCallV1;
    use aworkit_capability_host::{
        CancellationToken, FrozenModelGateway, ModelEventV1, ModelRequestV1, ProviderAcceptanceV1,
        ProviderEnginePortV1, ProviderError,
    };
    use aworkit_capability_host::{
        ModelToolEventV1, ModelToolExchangeV1, ModelToolRequestV1, ModelToolResultV1,
    };
    use aworkit_protocol::StableId;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};

    fn node(id: &str, node_type: &str) -> CompiledGraphNodeV1 {
        CompiledGraphNodeV1 {
            capability_warnings: Vec::new(),
            id: id.into(),
            node_type: node_type.into(),
            label: id.into(),
            configuration: json!({}),
            tool_bindings: Vec::new(),
        }
    }

    fn edge(source: &str, target: &str, route: Option<&str>) -> CompiledGraphEdgeV1 {
        CompiledGraphEdgeV1 {
            source: source.into(),
            target: target.into(),
            route: route.map(str::to_owned),
        }
    }

    #[test]
    fn predicates_evaluate_over_scalar_and_structured_values() {
        let text = json!("plan complete");
        assert!(evaluate_predicate(&json!({"kind":"always"}), &text).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"exists","path":"value"}), &text).unwrap());
        assert!(
            evaluate_predicate(
                &json!({"kind":"eq","path":"value","value":"plan complete"}),
                &text
            )
            .unwrap()
        );
        assert!(
            !evaluate_predicate(&json!({"kind":"eq","path":"value","value":"other"}), &text)
                .unwrap()
        );
        assert!(
            evaluate_predicate(&json!({"kind":"neq","path":"value","value":"other"}), &text)
                .unwrap()
        );
        let structured = json!({"text": "hello", "count": 3});
        assert!(
            evaluate_predicate(&json!({"kind":"eq","path":"count","value":3}), &structured)
                .unwrap()
        );
        assert!(
            evaluate_predicate(
                &json!({
                    "kind": "and",
                    "operands": [
                        {"kind":"eq","path":"text","value":"hello"},
                        {"kind":"neq","path":"count","value":4}
                    ]
                }),
                &structured,
            )
            .unwrap()
        );
        assert!(
            evaluate_predicate(
                &json!({"kind":"not","operand":{"kind":"eq","path":"text","value":"bye"}}),
                &structured,
            )
            .unwrap()
        );
    }

    #[test]
    fn predicate_string_equality_ignores_surrounding_whitespace() {
        // A model that separates its answer from its reasoning with a blank
        // line must not defeat a route that compares the answer, and padding
        // must never let a different value through.
        let padded = json!("\n\nSIMPLE");
        let equals_simple = json!({"kind":"eq","path":"value","value":"SIMPLE"});
        let not_simple = json!({"kind":"neq","path":"value","value":"SIMPLE"});
        let equals_complex = json!({"kind":"eq","path":"value","value":"COMPLEX"});
        let equals_padded = json!({"kind":"eq","path":"value","value":" SIMPLE "});
        assert!(evaluate_predicate(&equals_simple, &padded).unwrap());
        assert!(!evaluate_predicate(&not_simple, &padded).unwrap());
        assert!(!evaluate_predicate(&equals_complex, &padded).unwrap());
        // Padding on the expected side is ignored in the same way.
        assert!(evaluate_predicate(&equals_padded, &padded).unwrap());
        // Comparison stays typed: trimmed text never equals a number or a
        // structured value, and null still equals only null.
        let text_three = json!({"kind":"eq","path":"value","value":"3"});
        let object_text = json!({"kind":"eq","path":"value","value":"{\"a\":1}"});
        let equals_null = json!({"kind":"eq","path":"value","value":null});
        assert!(!evaluate_predicate(&text_three, &json!(3)).unwrap());
        assert!(!evaluate_predicate(&object_text, &json!({"a": 1})).unwrap());
        assert!(evaluate_predicate(&equals_null, &json!(null)).unwrap());
    }

    /// A provider whose plain answer carries the blank line some models put
    /// between their reasoning and the answer.
    struct PaddedAnswerProvider;

    impl ProviderEnginePortV1 for PaddedAnswerProvider {
        fn binding_id(&self) -> &str {
            "binding.loop"
        }

        fn version_hash(&self) -> &str {
            "hash.loop"
        }

        fn execute(
            &self,
            _: &ModelRequestV1,
            emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
        ) -> Result<ProviderAcceptanceV1, ProviderError> {
            emit(ModelEventV1::AssistantOutput("\n\nSIMPLE".to_owned()))?;
            emit(ModelEventV1::Usage {
                input_tokens: 3,
                output_tokens: 1,
                cache: Default::default(),
            })?;
            Ok(ProviderAcceptanceV1::Accepted)
        }
    }

    #[test]
    fn a_padded_model_call_answer_takes_the_true_route() {
        // Regression for chat.ba470e6a1d3ebc8c2aa7172503db9309cf5b5c75: the
        // model_call node handed the condition "\n\nSIMPLE", the equality test
        // was exact, and the Triage Router ran its grounded, tool-enabled
        // branch for a request its own classifier called SIMPLE.
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"classify.1","type":"model_call","configuration":{
                    "modelTierId":"tier:simple","maximumTokens":16
                }},
                {"id":"route.1","type":"condition","configuration":{
                    "predicate":{"kind":"eq","path":"value","value":"SIMPLE"}
                }},
                {"id":"quick.1","type":"parallel"},
                {"id":"deep.1","type":"parallel"},
                {"id":"out.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"classify.1"},
                {"id":"e2","source":"classify.1","target":"route.1"},
                {"id":"e3","source":"route.1","target":"quick.1","configuration":{"route":"true"}},
                {"id":"e4","source":"route.1","target":"deep.1","configuration":{"route":"false"}},
                {"id":"e5","source":"quick.1","target":"out.1"},
                {"id":"e6","source":"deep.1","target":"out.1"},
                {"id":"e7","source":"out.1","target":"wait.1"}
            ]
        });
        let compiled = compile_graph_pass(&document, &[]).expect("compiled routing graph");
        let gateway = FrozenModelGateway::new(vec![Box::new(PaddedAnswerProvider)]);
        let outcome = execute_graph_pass_observed(
            &compiled,
            &[WorkflowMessageV1 {
                role: "user".to_owned(),
                content: "how much calories does a glass of milk have?".to_owned(),
                images: Vec::new(),
            }],
            GraphPassBudgetV1 {
                maximum_timeout_recoveries: 1,
                maximum_tool_output_bytes: 65_536,
            },
            &gateway,
            &NoTools,
            &StableId::parse("invocation.route.test").expect("invocation id"),
            "request.route",
            "chat.route",
            "run.route",
            "binding.loop",
            "hash.loop",
            1_788_854_400_000,
            u64::MAX,
            None,
            None,
            None,
            &CancellationToken::default(),
            None,
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded);
        // The model_call node carries the trimmed answer, the condition is
        // presented with it, and the branch it did not take is skipped rather
        // than run.
        let classify = outcome
            .activity
            .iter()
            .find(|activity| activity.node_id == "classify.1" && activity.status == "completed")
            .expect("classify activity");
        assert_eq!(classify.output, Some(Value::String("SIMPLE".to_owned())));
        let route_input = outcome
            .activity
            .iter()
            .find(|activity| activity.node_id == "route.1" && activity.status == "started")
            .and_then(|activity| activity.input.clone());
        assert_eq!(route_input, Some(Value::String("SIMPLE".to_owned())));
        assert!(completed_nodes(&outcome).contains(&"quick.1".to_owned()));
        assert_eq!(activity_count(&outcome, "deep.1", "skipped"), 1);
    }

    #[test]
    fn topological_order_is_deterministic_and_document_ordered() {
        let nodes = vec![
            node("input.1", "input"),
            node("plan.1", "model_call"),
            node("agent.1", "agent"),
            node("wait.1", "wait"),
        ];
        let edges = vec![
            edge("input.1", "plan.1", None),
            edge("plan.1", "agent.1", None),
            edge("agent.1", "wait.1", None),
        ];
        let none = BTreeSet::new();
        assert_eq!(
            topological_order(&nodes, &edges, &none).unwrap(),
            vec!["input.1", "plan.1", "agent.1", "wait.1"]
        );
        let mut cyclic = edges.clone();
        cyclic.push(edge("wait.1", "input.1", None));
        assert!(
            topological_order(&nodes, &cyclic, &none)
                .unwrap_err()
                .contains("cycle")
        );
        // A declared feedback edge is excluded from the order, which is how a
        // bounded loop keeps a total, deterministic execution order.
        let looped = vec![
            edge("input.1", "plan.1", None),
            edge("plan.1", "agent.1", None),
            edge("agent.1", "wait.1", None),
            edge("agent.1", "plan.1", Some("feedback")),
        ];
        assert_eq!(
            topological_order(&nodes, &looped, &BTreeSet::from([3_usize])).unwrap(),
            vec!["input.1", "plan.1", "agent.1", "wait.1"]
        );
    }

    #[test]
    fn compiled_bounded_loop_carries_its_region_and_edge_roles() {
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"loop.1","type":"loop","configuration":{
                    "exitCondition":{"kind":"exists","path":"done"},
                    "maximumIterations":3
                }},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"loop.1"},
                {"id":"e2","source":"loop.1","target":"agent.1","configuration":{"route":"body"}},
                {"id":"e3","source":"loop.1","target":"wait.1","configuration":{"route":"exit"}},
                {"id":"e4","source":"loop.1","target":"wait.1","configuration":{"route":"fallback"}},
                {"id":"e5","source":"agent.1","target":"loop.1","configuration":{"route":"feedback"}}
            ]
        });
        let compiled = compile_graph_pass(&document, &[]).expect("compiled loop");
        let region = compiled.loops.get("loop.1").expect("declared loop");
        assert_eq!(region.region, vec!["agent.1".to_owned()]);
        assert_eq!(region.maximum_iterations, Some(3));
        assert_eq!(region.feedback_edge, 4);
        // The order stays total and deterministic: every node appears once and
        // the only transition that may point backwards is the feedback edge.
        assert_eq!(compiled.topological_order.len(), 4);
        let position = |id: &str| {
            compiled
                .topological_order
                .iter()
                .position(|candidate| candidate == id)
                .expect("node ordered")
        };
        for (index, edge) in compiled.edges.iter().enumerate() {
            if index == region.feedback_edge {
                continue;
            }
            assert!(
                position(&edge.source) < position(&edge.target),
                "transition {} -> {} must follow the order",
                edge.source,
                edge.target
            );
        }
    }

    /// A region that needs no provider: one pure node, optionally behind an
    /// approval gate, closed by the declared feedback edge.
    fn loop_document(predicate: Value, maximum: Option<u32>, gated: bool) -> Value {
        let mut loop_configuration = serde_json::Map::new();
        loop_configuration.insert("exitCondition".to_owned(), predicate);
        if let Some(maximum) = maximum {
            loop_configuration.insert("maximumIterations".to_owned(), json!(maximum));
        }
        let mut nodes = vec![
            json!({"id":"input.1","type":"input"}),
            json!({"id":"loop.1","type":"loop","configuration": Value::Object(loop_configuration)}),
            json!({"id":"parallel.1","type":"parallel"}),
            json!({"id":"wait.1","type":"wait"}),
            json!({"id":"wait.2","type":"wait"}),
        ];
        let mut edges = vec![
            json!({"id":"e1","source":"input.1","target":"loop.1"}),
            json!({"id":"e2","source":"loop.1","target":"parallel.1","configuration":{"route":"body"}}),
            json!({"id":"e3","source":"loop.1","target":"wait.1","configuration":{"route":"exit"}}),
            json!({"id":"e4","source":"loop.1","target":"wait.2","configuration":{"route":"fallback"}}),
        ];
        if gated {
            nodes.push(json!({"id":"gate.1","type":"approval","configuration":{}}));
            edges.push(json!({"id":"e5","source":"parallel.1","target":"gate.1"}));
            edges.push(json!({"id":"e6","source":"gate.1","target":"loop.1","configuration":{"route":"feedback"}}));
        } else {
            edges.push(json!({"id":"e5","source":"parallel.1","target":"loop.1","configuration":{"route":"feedback"}}));
        }
        json!({"schemaVersion":1,"nodes":nodes,"edges":edges})
    }

    struct NoTools;

    impl ModelToolInvocationPortV1 for NoTools {
        fn manage_model_context(
            &self,
            _: &FrozenModelGateway,
            _: &ModelResolutionPlanV1,
            _: &StableId,
            _: usize,
            _: Option<&AgentContextV1>,
            _: &mut ModelToolRequestV1,
            _: &CancellationToken,
            _: crate::runtime::compaction::Trigger,
        ) -> Result<crate::runtime::compaction::Preparation, String> {
            Ok(crate::runtime::compaction::Preparation {
                max_overflow_retries: 1,
                ..Default::default()
            })
        }
        fn invoke(
            &self,
            _: &StableId,
            _: u32,
            _: &ModelToolCallV1,
            _: &CancellationToken,
        ) -> Result<SettledModelToolCallV1, String> {
            Err("this graph binds no tools".to_owned())
        }
        fn commit_exchange(
            &self,
            _: &StableId,
            _: u32,
            _: &ModelToolExchangeV1,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn run_loop_pass(
        document: &Value,
        decision: Option<bool>,
        pending: Option<&PendingGraphPassStateV1>,
    ) -> GraphPassOutcomeV1 {
        run_loop_pass_with(document, decision, pending, &CancellationToken::default())
    }

    fn run_loop_pass_with(
        document: &Value,
        decision: Option<bool>,
        pending: Option<&PendingGraphPassStateV1>,
        cancellation: &CancellationToken,
    ) -> GraphPassOutcomeV1 {
        let compiled = compile_graph_pass(document, &[]).expect("compiled loop graph");
        let gateway = FrozenModelGateway::new(Vec::new());
        execute_graph_pass_observed(
            &compiled,
            &[WorkflowMessageV1 {
                role: "user".to_owned(),
                content: "go".to_owned(),
                images: Vec::new(),
            }],
            GraphPassBudgetV1 {
                maximum_timeout_recoveries: 1,
                maximum_tool_output_bytes: 65_536,
            },
            &gateway,
            &NoTools,
            &StableId::parse("invocation.loop.test").expect("invocation id"),
            "request.loop",
            "chat.loop",
            "run.loop",
            "binding.loop",
            "hash.loop",
            1_788_854_400_000,
            u64::MAX,
            pending,
            decision,
            None,
            cancellation,
            None,
        )
    }

    fn activity_count(outcome: &GraphPassOutcomeV1, node_id: &str, status: &str) -> usize {
        outcome
            .activity
            .iter()
            .filter(|activity| activity.node_id == node_id && activity.status == status)
            .count()
    }

    fn completed_nodes(outcome: &GraphPassOutcomeV1) -> Vec<String> {
        outcome
            .activity
            .iter()
            .filter(|activity| activity.status == "completed")
            .map(|activity| activity.node_id.clone())
            .collect()
    }

    #[test]
    fn a_converging_node_runs_when_one_branch_was_skipped() {
        // A condition splits into two branches that each have an intermediate
        // node before converging on the same output. The branch the condition
        // did not take activates no transition, so it must not hold the
        // converge node (and the wait behind it) back.
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"cond.1","type":"condition","configuration":{"predicate":{"kind":"always"}}},
                {"id":"branch.1","type":"parallel"},
                {"id":"branch.2","type":"parallel"},
                {"id":"out.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"cond.1"},
                {"id":"e2","source":"cond.1","target":"branch.1","sourcePort":"true","configuration":{"route":"true"}},
                {"id":"e3","source":"cond.1","target":"branch.2","sourcePort":"false","configuration":{"route":"false"}},
                {"id":"e4","source":"branch.1","target":"out.1"},
                {"id":"e5","source":"branch.2","target":"out.1"},
                {"id":"e6","source":"out.1","target":"wait.1"}
            ]
        });
        let outcome = run_loop_pass(&document, None, None);
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded);
        assert_eq!(
            completed_nodes(&outcome),
            vec!["input.1", "cond.1", "branch.1", "out.1", "wait.1"]
        );
        assert_eq!(activity_count(&outcome, "branch.2", "skipped"), 1);
        assert_eq!(activity_count(&outcome, "out.1", "completed"), 1);
        assert_eq!(activity_count(&outcome, "wait.1", "completed"), 1);
    }

    #[test]
    fn a_loop_whose_exit_condition_holds_runs_no_iteration() {
        let outcome = run_loop_pass(
            &loop_document(json!({"kind": "always"}), Some(3), false),
            None,
            None,
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded);
        assert_eq!(activity_count(&outcome, "parallel.1", "started"), 0);
        assert_eq!(
            completed_nodes(&outcome),
            vec!["input.1", "loop.1", "wait.1"]
        );
        let evaluation = outcome
            .activity
            .iter()
            .find(|activity| activity.status == "evaluated")
            .expect("exit condition evaluation");
        assert_eq!(
            evaluation.loop_frame,
            Some(GraphLoopFrameV1 {
                header_id: "loop.1".to_owned(),
                iteration: 1,
                maximum_iterations: Some(3),
            })
        );
        assert!(evaluation.summary.contains("exit condition true"));
    }

    #[test]
    fn exhausting_the_iteration_bound_takes_the_fallback_transition() {
        let outcome = run_loop_pass(
            &loop_document(json!({"kind": "exists", "path": "done"}), Some(2), false),
            None,
            None,
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded);
        // Two admitted iterations, three evaluations, and an explicit limit
        // outcome instead of a silent stop.
        assert_eq!(activity_count(&outcome, "parallel.1", "completed"), 2);
        assert_eq!(activity_count(&outcome, "loop.1", "evaluated"), 3);
        assert_eq!(activity_count(&outcome, "loop.1", "limit-exceeded"), 1);
        let frames = outcome
            .activity
            .iter()
            .filter(|activity| activity.node_id == "parallel.1" && activity.status == "completed")
            .map(|activity| activity.loop_frame.as_ref().map(|frame| frame.iteration))
            .collect::<Vec<_>>();
        assert_eq!(frames, vec![Some(1), Some(2)]);
        // The fallback route runs and the normal exit route is left behind.
        assert!(completed_nodes(&outcome).contains(&"wait.2".to_owned()));
        assert_eq!(activity_count(&outcome, "wait.1", "completed"), 0);
    }

    #[test]
    fn a_resumed_iteration_receives_what_the_previous_iteration_produced() {
        let document = loop_document(json!({"kind": "exists", "path": "done"}), Some(3), true);
        let suspended = run_loop_pass(&document, None, None);
        let mut pending = suspended.pending_state.expect("pending state");
        // Continue as iteration 2, whose input is what iteration 1's region
        // produced. Only the region's output is restored, so a loop that failed
        // to carry it forward would give the entry node nothing at all.
        pending.loop_frames = vec![LoopFrameStateV1 {
            header_id: "loop.1".to_owned(),
            iteration: 2,
            completed_this_iteration: Vec::new(),
        }];
        pending.values.clear();
        pending
            .values
            .insert("gate.1".to_owned(), json!("second-round"));
        pending.completed.clear();
        pending.activity.clear();

        let resumed = run_loop_pass(&document, Some(true), Some(&pending));
        let entry = resumed
            .activity
            .iter()
            .find(|activity| activity.node_id == "parallel.1" && activity.status == "started")
            .expect("the region entry node starts");
        assert_eq!(entry.input, Some(json!("second-round")));
    }

    #[test]
    fn an_unbounded_loop_reports_itself_and_exits_on_its_condition() {
        let outcome = run_loop_pass(
            &loop_document(json!({"kind": "always"}), None, false),
            None,
            None,
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded);
        // A loop without a declared bound repeats until its frozen exit
        // condition holds, and says so in its own evidence.
        assert_eq!(activity_count(&outcome, "parallel.1", "started"), 0);
        assert_eq!(activity_count(&outcome, "loop.1", "limit-exceeded"), 0);
        let opening = outcome
            .activity
            .iter()
            .find(|activity| activity.node_id == "loop.1" && activity.status == "started")
            .expect("loop started");
        assert!(
            opening.summary.contains("unbounded loop"),
            "{}",
            opening.summary
        );
        assert_eq!(
            opening
                .loop_frame
                .as_ref()
                .and_then(|frame| frame.maximum_iterations),
            None
        );
    }

    #[test]
    fn an_unbounded_loop_still_yields_to_a_stop() {
        // Without a declared bound the exit condition is the only natural stop,
        // so cancellation must still be observed between iterations.
        let cancellation = CancellationToken::default();
        cancellation.cancel();
        let outcome = run_loop_pass_with(
            &loop_document(json!({"kind": "exists", "path": "done"}), None, false),
            None,
            None,
            &cancellation,
        );
        assert!(
            outcome.stopped_state.is_some(),
            "an unbounded loop must stop when the pass is cancelled"
        );
        assert_eq!(activity_count(&outcome, "parallel.1", "completed"), 0);
    }

    #[test]
    fn bounded_loop_execution_is_deterministic() {
        let document = loop_document(json!({"kind": "exists", "path": "done"}), Some(2), false);
        let first = run_loop_pass(&document, None, None);
        let second = run_loop_pass(&document, None, None);
        assert_eq!(
            serde_json::to_value(&first.activity).expect("first activity"),
            serde_json::to_value(&second.activity).expect("second activity")
        );
    }

    #[test]
    fn a_suspension_inside_a_region_resumes_its_own_iteration() {
        let document = loop_document(json!({"kind": "exists", "path": "done"}), Some(2), true);
        let suspended = run_loop_pass(&document, None, None);
        assert_eq!(suspended.status, GraphPassStatusV1::AwaitingApproval);
        let pending = suspended.pending_state.expect("pending state");
        assert_eq!(
            pending.loop_frames,
            vec![LoopFrameStateV1 {
                header_id: "loop.1".to_owned(),
                iteration: 1,
                completed_this_iteration: vec!["parallel.1".to_owned()],
            }]
        );

        let resumed = run_loop_pass(&document, Some(true), Some(&pending));
        assert_eq!(resumed.status, GraphPassStatusV1::Succeeded);
        // Iteration 1 settled the parallel node before the gate; the resume
        // continues that iteration without replaying it, and iteration 2 runs
        // the region once more.
        assert_eq!(activity_count(&resumed, "parallel.1", "completed"), 2);
        assert_eq!(activity_count(&resumed, "gate.1", "completed"), 2);
        assert_eq!(activity_count(&resumed, "loop.1", "limit-exceeded"), 1);
        assert!(completed_nodes(&resumed).contains(&"wait.2".to_owned()));
    }

    #[test]
    fn value_text_stringifies_results() {
        assert_eq!(value_text(&json!("hello")), "hello");
        assert_eq!(value_text(&json!({"a":1})), r#"{"a":1}"#);
        assert_eq!(value_text(&json!(null)), "");
    }

    #[test]
    fn a_plan_review_source_is_recognized_and_the_plan_is_rendered_readably() {
        let mut plan_node = node("plan.1", "model_call");
        plan_node.configuration = json!({"modelTierId": "tier:balanced", "outputContract": "plan"});
        let nodes = vec![plan_node, node("approval.1", "approval")];
        let edges = vec![edge("plan.1", "approval.1", None)];
        let executed = BTreeSet::from(["plan.1".to_string()]);
        assert_eq!(
            plan_review_source(
                &edges,
                &BTreeSet::from([0]),
                &executed,
                &nodes,
                "approval.1"
            )
            .map(|node| node.id.as_str()),
            Some("plan.1")
        );
        // A model call without the plan contract is not a plan review.
        let mut plain = node("plan.1", "model_call");
        plain.configuration = json!({"modelTierId": "tier:balanced"});
        let nodes = vec![plain, node("approval.1", "approval")];
        assert!(
            plan_review_source(
                &edges,
                &BTreeSet::from([0]),
                &executed,
                &nodes,
                "approval.1"
            )
            .is_none()
        );
        // A skipped transition is not a plan review either.
        assert!(
            plan_review_source(&edges, &BTreeSet::new(), &executed, &nodes, "approval.1").is_none()
        );

        let summary = approval_value_summary(&json!({
            "goal": "Ship task 110",
            "openQuestions": ["Which gate?"],
            "evidenceNeeded": ["The workflow contract"],
            "toolOrder": ["Update the catalog", "Add tests"],
        }));
        assert!(summary.contains("Goal: Ship task 110"));
        assert!(summary.contains("- Update the catalog"));
        assert_eq!(approval_value_summary(&json!("plain value")), "plain value");
        assert_eq!(approval_value_summary(&json!(null)), "");
    }

    #[test]
    fn control_values_cross_active_edges_and_skipped_branches_contribute_nothing() {
        let edges = vec![
            edge("approval.1", "agent.1", None),
            edge("condition.1", "agent.1", Some("true")),
        ];
        let values = BTreeMap::from([
            ("approval.1".to_string(), json!("the plan")),
            ("condition.1".to_string(), json!("routed plan")),
        ]);
        let approval_executed = BTreeSet::from(["approval.1".to_string()]);
        // The active approval transition carries its value into the Agent.
        assert_eq!(
            carried_value(
                &edges,
                &BTreeSet::from([0]),
                &approval_executed,
                &values,
                "agent.1"
            ),
            json!("the plan")
        );
        // A skipped branch activates no transition, so no value is invented.
        assert_eq!(
            carried_value(
                &edges,
                &BTreeSet::new(),
                &approval_executed,
                &values,
                "agent.1"
            ),
            json!(null)
        );
        // An active transition from a node that never executed carries nothing.
        assert_eq!(
            carried_value(
                &edges,
                &BTreeSet::from([1]),
                &approval_executed,
                &values,
                "agent.1"
            ),
            json!(null)
        );
    }

    #[test]
    fn terminal_control_nodes_have_user_facing_completion_summaries() {
        assert_eq!(
            node_completion_summary(&node("output.1", "output")),
            "Response prepared."
        );
        assert_eq!(
            node_completion_summary(&node("wait.1", "wait")),
            "Ready for another message."
        );
        assert_eq!(
            node_completion_summary(&node("completion.1", "completion")),
            "Workflow completed."
        );
    }

    #[test]
    fn model_node_parameters_keep_explicit_overrides_and_omit_inherited_values() {
        assert_eq!(
            node_model_parameters(&json!({
                "reasoningEffort": "xhigh",
                "enableThinking": false,
                "instructions": "ignored"
            })),
            std::collections::BTreeMap::from([
                ("enableThinking".into(), json!(false)),
                ("reasoningEffort".into(), json!("xhigh")),
            ])
        );
        assert!(
            node_model_parameters(&json!({
                "reasoningEffort": null,
                "enableThinking": null
            }))
            .is_empty()
        );
    }
    // ---- Fresh context, output contracts and quality-gate workflow tests ----

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use aworkit_capability_host::model_images::{ImageAttachmentV1, ModelImageResolver};
    use sha2::{Digest, Sha256};

    fn image_bytes(tag: char) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(format!("test-image-{tag}").as_bytes());
        bytes
    }

    fn attachment(tag: char, name: &str) -> Value {
        let bytes = image_bytes(tag);
        json!({
            "id": format!("{:x}", Sha256::digest(&bytes)),
            "name": name,
            "mimeType": "image/png",
            "byteLength": bytes.len()
        })
    }

    struct FixedImageResolver;

    impl ModelImageResolver for FixedImageResolver {
        fn read(&self, image: &ImageAttachmentV1) -> Result<Vec<u8>, ProviderError> {
            for tag in ['a', 'b', 'c', 'd'] {
                let bytes = image_bytes(tag);
                if format!("{:x}", Sha256::digest(&bytes)) == image.id {
                    return Ok(bytes);
                }
            }
            Err(ProviderError::Failed("missing test image".into()))
        }
    }

    fn producer_output() -> String {
        json!({
            "artifact": "producer-artifact-42",
            "overallScore": 0,
            "hardVetoes": [],
            "images": [attachment('a', "frame.png")]
        })
        .to_string()
    }

    fn judge_schema_contract() -> Value {
        json!({
            "kind": "json_schema",
            "name": "judge_verdict",
            "schema": {
                "type": "object",
                "properties": {
                    "overallScore": {"type": "number", "minimum": 0, "maximum": 100},
                    "hardVetoes": {"type": "array", "items": {"type": "string"}},
                    "summary": {"type": "string"}
                },
                "required": ["overallScore", "hardVetoes"],
                "additionalProperties": false
            }
        })
    }

    fn producer_schema_contract() -> Value {
        json!({
            "kind": "json_schema",
            "name": "producer_draft",
            "schema": {
                "type": "object",
                "properties": {
                    "artifact": {"type": "string"},
                    "overallScore": {"type": "number"},
                    "hardVetoes": {"type": "array", "items": {"type": "string"}},
                    "images": {"type": "array", "items": {"type": "object"}}
                },
                "required": ["artifact", "overallScore", "hardVetoes"]
            }
        })
    }

    struct ScriptedProvider {
        recorded: Arc<Mutex<Vec<Value>>>,
        replies: Arc<Mutex<VecDeque<String>>>,
    }

    impl ScriptedProvider {
        fn new(
            recorded: Arc<Mutex<Vec<Value>>>,
            replies: Vec<&str>,
        ) -> Self {
            Self {
                recorded,
                replies: Arc::new(Mutex::new(replies.into_iter().map(str::to_owned).collect())),
            }
        }
    }

    impl ProviderEnginePortV1 for ScriptedProvider {
        fn binding_id(&self) -> &str {
            "binding.loop"
        }

        fn version_hash(&self) -> &str {
            "hash.loop"
        }

        fn execute(
            &self,
            request: &ModelRequestV1,
            emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
        ) -> Result<ProviderAcceptanceV1, ProviderError> {
            let rendered = serde_json::to_string(&request.input).unwrap_or_default();
            self.recorded.lock().expect("recorded").push(request.input.clone());
            let reply = if rendered.contains("DIRECTOR_INSTRUCTIONS") {
                "director-output-SECRET".to_owned()
            } else if rendered.contains("PRODUCER_INSTRUCTIONS") {
                producer_output()
            } else {
                self.replies
                    .lock()
                    .expect("replies")
                    .pop_front()
                    .unwrap_or_else(|| r#"{"overallScore":92,"hardVetoes":[],"summary":"ok"}"#.to_owned())
            };
            emit(ModelEventV1::AssistantOutput(reply))?;
            emit(ModelEventV1::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache: Default::default(),
            })?;
            Ok(ProviderAcceptanceV1::Accepted)
        }
    }

    /// Authority exposing project context and rejecting unexpected automatic
    /// context preparation for the fresh-context node under test.
    struct GuardAuthority;

    impl ModelToolInvocationPortV1 for GuardAuthority {
        fn project_context(&self) -> Option<Value> {
            Some(json!({"name": "project-secret", "directory": "/secret/project"}))
        }
        fn manage_model_context(
            &self,
            _: &FrozenModelGateway,
            _: &ModelResolutionPlanV1,
            _: &StableId,
            _: usize,
            agent: Option<&AgentContextV1>,
            request: &mut ModelToolRequestV1,
            _: &CancellationToken,
            _: crate::runtime::compaction::Trigger,
        ) -> Result<crate::runtime::compaction::Preparation, String> {
            if agent.is_some_and(|agent| agent.fresh_context) {
                return Ok(crate::runtime::compaction::Preparation::default());
            }
            let rendered = serde_json::to_string(&request.input).unwrap_or_default();
            if rendered.contains("JUDGE_INSTRUCTIONS")
                || rendered.contains("FRESH_MODEL_INSTRUCTIONS")
            {
                return Err("ambient context preparation must not run for fresh context".into());
            }
            Ok(crate::runtime::compaction::Preparation {
                max_overflow_retries: 1,
                ..Default::default()
            })
        }
        fn invoke(
            &self,
            _: &StableId,
            _: u32,
            call: &ModelToolCallV1,
            _: &CancellationToken,
        ) -> Result<SettledModelToolCallV1, String> {
            Ok(SettledModelToolCallV1 {
                result: ModelToolResultV1 {
                    call_id: call.call_id.clone(),
                    images: Vec::new(),
                    content: json!({"artifact": "TOOL-OBSERVED"}),
                    is_error: false,
                },
                activity: crate::runtime::tool_loop::WorkflowToolActivityV1 {
                    call_id: call.call_id.clone(),
                    invocation_id: StableId::parse(format!("invoke.{}", call.call_id))
                        .expect("activity invocation id"),
                    capability_id: call.capability_id.clone(),
                    path: String::new(),
                    status: "completed".into(),
                    summary: "tool settled".into(),
                    outcome_hash: String::new(),
                    replayed: false,
                },
            })
        }
        fn commit_exchange(
            &self,
            _: &StableId,
            _: u32,
            _: &ModelToolExchangeV1,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn quality_gate_document() -> Value {
        json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"director.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"DIRECTOR_INSTRUCTIONS"
                }},
                {"id":"producer.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"PRODUCER_INSTRUCTIONS",
                    "outputContract": producer_schema_contract()
                }},
                {"id":"loop.1","type":"loop","configuration":{
                    "maximumIterations":3,
                    "exitCondition":{"kind":"all","operands":[
                        {"kind":"gte","path":"overallScore","value":88},
                        {"kind":"length_eq","path":"hardVetoes","value":0}
                    ]}
                }},
                {"id":"judge.1","type":"agent","configuration":{
                    "modelTierId":"tier:balanced",
                    "toolIds":[],
                    "freshContext":true,
                    "instructions":"JUDGE_INSTRUCTIONS",
                    "outputContract": judge_schema_contract()
                }},
                {"id":"out.1","type":"output","label":"Pass"},
                {"id":"quarantine.1","type":"output","label":"Quarantine"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"director.1"},
                {"id":"e2","source":"director.1","target":"producer.1"},
                {"id":"e3","source":"producer.1","target":"loop.1"},
                {"id":"e4","source":"loop.1","target":"judge.1","configuration":{"route":"body"}},
                {"id":"e5","source":"judge.1","target":"loop.1","configuration":{"route":"feedback"}},
                {"id":"e6","source":"loop.1","target":"out.1","configuration":{"route":"exit"}},
                {"id":"e7","source":"loop.1","target":"quarantine.1","configuration":{"route":"fallback"}},
                {"id":"e8","source":"out.1","target":"wait.1"},
                {"id":"e9","source":"quarantine.1","target":"wait.1"}
            ]
        })
    }

    fn run_scripted_graph(
        document: &Value,
        conversation: &[WorkflowMessageV1],
        replies: Vec<&str>,
        recorded: Arc<Mutex<Vec<Value>>>,
    ) -> GraphPassOutcomeV1 {
        let compiled = compile_graph_pass(document, &[]).expect("compiled graph");
        let gateway = FrozenModelGateway::new(vec![Box::new(ScriptedProvider::new(
            recorded,
            replies,
        ))])
        .with_image_resolver(Arc::new(FixedImageResolver));
        let outcome = execute_graph_pass_observed(
            &compiled,
            conversation,
            GraphPassBudgetV1 {
                maximum_timeout_recoveries: 1,
                maximum_tool_output_bytes: 65_536,
            },
            &gateway,
            &GuardAuthority,
            &StableId::parse("invocation.gate.test").expect("invocation id"),
            "request.gate",
            "chat.gate",
            "run.gate",
            "binding.loop",
            "hash.loop",
            1_788_854_400_000,
            u64::MAX,
            None,
            None,
            None,
            &CancellationToken::default(),
            None,
        );
        outcome
    }

    #[test]
    fn fresh_judge_quality_gate_routes_pass_body_and_fallback_with_clean_context() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let conversation = vec![
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-HISTORY-PRIVATE".into(),
                images: vec![
                    serde_json::from_value(attachment('b', "ambient.png")).unwrap(),
                ],
            },
            WorkflowMessageV1 {
                role: "assistant".into(),
                content: "CHAT-ASSISTANT-PRIVATE".into(),
                images: Vec::new(),
            },
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-LATEST-PRIVATE".into(),
                images: Vec::new(),
            },
        ];
        let outcome = run_scripted_graph(
            &quality_gate_document(),
            &conversation,
            vec![
                r#"```json
{"overallScore": 92, "hardVetoes": [], "summary": "pass"}
```"#,
            ],
            recorded.clone(),
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded, "{:?}", outcome.error);
        assert_eq!(activity_count(&outcome, "judge.1", "completed"), 1);
        assert_eq!(activity_count(&outcome, "out.1", "completed"), 1);
        assert_eq!(activity_count(&outcome, "quarantine.1", "completed"), 0);
        assert!(completed_nodes(&outcome).contains(&"wait.1".to_owned()));

        let requests = recorded.lock().unwrap().clone();
        let judge = requests
            .iter()
            .find(|input| {
                serde_json::to_string(input)
                    .unwrap_or_default()
                    .contains("JUDGE_INSTRUCTIONS")
            })
            .expect("recorded judge request");
        let rendered = serde_json::to_string(judge).unwrap_or_default();
        let messages = judge["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2, "fresh judge has only its system and upstream payload");
        assert_eq!(messages[0]["role"], "system");
        let system = messages[0]["content"].as_str().unwrap_or_default();
        assert!(system.contains("JUDGE_INSTRUCTIONS"));
        assert!(system.contains("judge_verdict"));
        assert!(system.contains("overallScore"));
        assert_eq!(messages[1]["role"], "user");
        let user = messages[1]["content"].as_str().unwrap_or_default();
        assert!(user.contains("producer-artifact-42"));
        assert!(user.contains("\"overallScore\":0"));
        let images = messages[1]["images"].as_array().expect("explicit upstream images");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["name"], "frame.png");
        for forbidden in [
            "CHAT-HISTORY-PRIVATE",
            "CHAT-ASSISTANT-PRIVATE",
            "CHAT-LATEST-PRIVATE",
            "director-output-SECRET",
            "DIRECTOR_INSTRUCTIONS",
            "PRODUCER_INSTRUCTIONS",
            "project-secret",
            "ambient.png",
            "ambient context preparation",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "fresh judge prompt leaked '{forbidden}': {rendered}"
            );
        }

        // Failing score below 88 sends the loop back to its body, and a later
        // passing verdict exits.
        let recorded_retry = Arc::new(Mutex::new(Vec::new()));
        let retry_outcome = run_scripted_graph(
            &quality_gate_document(),
            &conversation,
            vec![
                r#"{"overallScore": 70, "hardVetoes": [], "summary": "revise"}"#,
                r#"{"overallScore": 91, "hardVetoes": [], "summary": "pass"}"#,
            ],
            recorded_retry,
        );
        assert_eq!(retry_outcome.status, GraphPassStatusV1::Succeeded, "{:?}", retry_outcome.error);
        assert_eq!(activity_count(&retry_outcome, "judge.1", "completed"), 2);
        assert_eq!(activity_count(&retry_outcome, "out.1", "completed"), 1);
        assert_eq!(activity_count(&retry_outcome, "quarantine.1", "completed"), 0);

        // Exhausting maxIterations routes to the explicit fallback (Quarantine).
        let recorded_exhausted = Arc::new(Mutex::new(Vec::new()));
        let exhausted = run_scripted_graph(
            &quality_gate_document(),
            &conversation,
            vec![
                r#"{"overallScore": 60, "hardVetoes": []}"#,
                r#"{"overallScore": 65, "hardVetoes": []}"#,
                r#"{"overallScore": 70, "hardVetoes": []}"#,
            ],
            recorded_exhausted,
        );
        assert_eq!(exhausted.status, GraphPassStatusV1::Succeeded, "{:?}", exhausted.error);
        assert_eq!(activity_count(&exhausted, "judge.1", "completed"), 3);
        assert_eq!(activity_count(&exhausted, "out.1", "completed"), 0);
        assert_eq!(activity_count(&exhausted, "quarantine.1", "completed"), 1);
        assert_eq!(activity_count(&exhausted, "loop.1", "limit-exceeded"), 1);
    }

    #[test]
    fn fresh_model_call_excludes_history_project_and_ambient_images_but_keeps_explicit_payload() {
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"producer.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"PRODUCER_INSTRUCTIONS",
                    "outputContract": producer_schema_contract()
                }},
                {"id":"fresh.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"FRESH_MODEL_INSTRUCTIONS",
                    "freshContext":true
                }},
                {"id":"out.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"producer.1"},
                {"id":"e2","source":"producer.1","target":"fresh.1"},
                {"id":"e3","source":"fresh.1","target":"out.1"},
                {"id":"e4","source":"out.1","target":"wait.1"}
            ]
        });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let conversation = vec![
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-HISTORY-PRIVATE".into(),
                images: vec![
                    serde_json::from_value(attachment('b', "ambient-dev.png")).unwrap(),
                ],
            },
            WorkflowMessageV1 {
                role: "assistant".into(),
                content: "CHAT-ASSISTANT-PRIVATE".into(),
                images: Vec::new(),
            },
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-LATEST-PRIVATE".into(),
                images: vec![
                    serde_json::from_value(attachment('c', "ambient-user.png")).unwrap(),
                ],
            },
        ];
        let outcome = run_scripted_graph(
            &document,
            &conversation,
            vec!["fresh-model-answer"],
            recorded.clone(),
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded, "{:?}", outcome.error);
        let requests = recorded.lock().unwrap().clone();
        let fresh = requests
            .iter()
            .find(|input| {
                serde_json::to_string(input)
                    .unwrap_or_default()
                    .contains("FRESH_MODEL_INSTRUCTIONS")
            })
            .expect("fresh model request");
        let rendered = serde_json::to_string(fresh).unwrap_or_default();
        let messages = fresh["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"].as_str().unwrap_or_default().contains("FRESH_MODEL_INSTRUCTIONS"));
        assert_eq!(messages[1]["role"], "user");
        let upstream = messages[1]["content"].as_str().unwrap_or_default();
        assert!(upstream.contains("producer-artifact-42"));
        let images = messages[1]["images"].as_array().expect("explicit images");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["name"], "frame.png");
        for forbidden in [
            "CHAT-HISTORY-PRIVATE",
            "CHAT-ASSISTANT-PRIVATE",
            "CHAT-LATEST-PRIVATE",
            "project-secret",
            "ambient-dev.png",
            "ambient-user.png",
            "ambient context preparation",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "fresh model_call leaked '{forbidden}': {rendered}"
            );
        }
    }

    fn contract_document(contract: Value, predicate: Value) -> Value {
        json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"contract.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"CONTRACT_INSTRUCTIONS",
                    "outputContract": contract
                }},
                {"id":"route.1","type":"condition","configuration":{"predicate": predicate}},
                {"id":"pass.1","type":"output"},
                {"id":"fail.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"contract.1"},
                {"id":"e2","source":"contract.1","target":"route.1"},
                {"id":"e3","source":"route.1","target":"pass.1","configuration":{"route":"true"}},
                {"id":"e4","source":"route.1","target":"fail.1","configuration":{"route":"false"}},
                {"id":"e5","source":"pass.1","target":"wait.1"},
                {"id":"e6","source":"fail.1","target":"wait.1"}
            ]
        })
    }

    #[test]
    fn model_call_json_schema_repairs_invalid_output_then_feeds_predicates() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let contract = json!({
            "kind": "json_schema",
            "name": "score_contract",
            "schema": {
                "type": "object",
                "properties": {
                    "overallScore": {"type": "number", "minimum": 0, "maximum": 100},
                    "hardVetoes": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["overallScore", "hardVetoes"],
                "additionalProperties": false
            }
        });
        let outcome = run_scripted_graph(
            &contract_document(
                contract,
                json!({"kind":"gte","path":"overallScore","value":88}),
            ),
            &[WorkflowMessageV1 {
                role: "user".into(),
                content: "judge this".into(),
                images: Vec::new(),
            }],
            vec!["not json", r#"{"overallScore": 90, "hardVetoes": []}"#],
            recorded.clone(),
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded, "{:?}", outcome.error);
        assert_eq!(activity_count(&outcome, "pass.1", "completed"), 1);
        assert_eq!(activity_count(&outcome, "fail.1", "completed"), 0);
        let requests = recorded.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        let retry_rendered = serde_json::to_string(&requests[1]).unwrap_or_default();
        assert!(retry_rendered.contains("score_contract"));
        assert!(retry_rendered.contains("expected one JSON value"));
    }

    #[test]
    fn model_call_json_schema_exhausted_repairs_fail_structurally() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let contract = json!({
            "kind": "json_schema",
            "name": "score_contract",
            "schema": {
                "type": "object",
                "properties": {
                    "overallScore": {"type": "number"},
                    "hardVetoes": {"type": "array"}
                },
                "required": ["overallScore", "hardVetoes"]
            }
        });
        let outcome = run_scripted_graph(
            &contract_document(contract, json!({"kind":"always"})),
            &[WorkflowMessageV1 {
                role: "user".into(),
                content: "judge this".into(),
                images: Vec::new(),
            }],
            vec![
                r#"{"overallScore": 10}"#,
                r#"{"overallScore": 20}"#,
                r#"{"overallScore": 30}"#,
            ],
            recorded.clone(),
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Failed);
        let error = outcome.error.expect("structured failure");
        assert!(error.contains("score_contract"), "{error}");
        assert!(error.contains("hardVetoes"), "{error}");
        assert!(error.contains("repair attempt"), "{error}");
        assert_eq!(recorded.lock().unwrap().len(), 3);
    }

    fn agent_contract_document(contract: Value, fresh: bool) -> Value {
        json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"judge.1","type":"agent","configuration":{
                    "modelTierId":"tier:balanced",
                    "toolIds":[],
                    "freshContext": fresh,
                    "instructions":"JUDGE_INSTRUCTIONS",
                    "outputContract": contract
                }},
                {"id":"route.1","type":"condition","configuration":{
                    "predicate":{"kind":"all","operands":[
                        {"kind":"gte","path":"overallScore","value":88},
                        {"kind":"length_eq","path":"hardVetoes","value":0}
                    ]}
                }},
                {"id":"pass.1","type":"output"},
                {"id":"fail.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"judge.1"},
                {"id":"e2","source":"judge.1","target":"route.1"},
                {"id":"e3","source":"route.1","target":"pass.1","configuration":{"route":"true"}},
                {"id":"e4","source":"route.1","target":"fail.1","configuration":{"route":"false"}},
                {"id":"e5","source":"pass.1","target":"wait.1"},
                {"id":"e6","source":"fail.1","target":"wait.1"}
            ]
        })
    }

    #[test]
    fn agent_output_contract_repairs_final_answer_and_returns_parsed_json() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_scripted_graph(
            &agent_contract_document(judge_schema_contract(), true),
            &[WorkflowMessageV1 {
                role: "user".into(),
                content: "judge this".into(),
                images: Vec::new(),
            }],
            vec![
                r#"{"overallScore": "high", "hardVetoes": []}"#,
                r#"{"overallScore": 90, "hardVetoes": []}"#,
            ],
            recorded.clone(),
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded, "{:?}", outcome.error);
        assert_eq!(activity_count(&outcome, "pass.1", "completed"), 1);
        assert_eq!(activity_count(&outcome, "fail.1", "completed"), 0);
        let requests = recorded.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        let retry = serde_json::to_string(&requests[1]).unwrap_or_default();
        assert!(retry.contains("judge_verdict"));
        assert!(retry.contains("$.overallScore"));

        let exhausted_recorded = Arc::new(Mutex::new(Vec::new()));
        let exhausted = run_scripted_graph(
            &agent_contract_document(judge_schema_contract(), true),
            &[WorkflowMessageV1 {
                role: "user".into(),
                content: "judge this".into(),
                images: Vec::new(),
            }],
            vec![
                r#"{"overallScore": 50, "hardVetoes": []}"#,
                r#"{"overallScore": 50, "hardVetoes": []}"#,
                r#"{"overallScore": 50, "hardVetoes": []}"#,
            ],
            exhausted_recorded.clone(),
        );
        // A valid schema answer is accepted even below the loop threshold; it
        // simply routes false here. Verify a structurally invalid answer fails.
        assert_eq!(exhausted.status, GraphPassStatusV1::Succeeded);
        assert_eq!(activity_count(&exhausted, "fail.1", "completed"), 1);
        let invalid_recorded = Arc::new(Mutex::new(Vec::new()));
        let invalid = run_scripted_graph(
            &agent_contract_document(judge_schema_contract(), true),
            &[WorkflowMessageV1 {
                role: "user".into(),
                content: "judge this".into(),
                images: Vec::new(),
            }],
            vec![
                r#"{"overallScore": "bad", "hardVetoes": []}"#,
                r#"{"overallScore": "bad", "hardVetoes": []}"#,
                r#"{"overallScore": "bad", "hardVetoes": []}"#,
            ],
            invalid_recorded.clone(),
        );
        assert_eq!(invalid.status, GraphPassStatusV1::Failed);
        let error = invalid.error.expect("agent contract failure");
        assert!(error.contains("judge_verdict"), "{error}");
        assert!(error.contains("$.overallScore"), "{error}");
        assert_eq!(invalid_recorded.lock().unwrap().len(), 3);
    }

    #[test]
    fn workflow_predicate_numeric_length_and_alias_operators_are_strict() {
        let verdict = json!({"overallScore": 88, "hardVetoes": [], "label": "88"});
        assert!(evaluate_predicate(&json!({"kind":"gte","path":"overallScore","value":88}), &verdict).unwrap());
        assert!(!evaluate_predicate(&json!({"kind":"gt","path":"overallScore","value":88}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"lte","path":"overallScore","value":88}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"lt","path":"overallScore","value":100}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"length_eq","path":"hardVetoes","value":0}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"length_gte","path":"hardVetoes","value":0}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"length_lte","path":"hardVetoes","value":1}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"ne","path":"overallScore","value":89}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"all","operands":[
            {"kind":"gte","path":"overallScore","value":88},
            {"kind":"length_eq","path":"hardVetoes","value":0}
        ]}), &verdict).unwrap());
        assert!(evaluate_predicate(&json!({"kind":"any","operands":[
            {"kind":"lt","path":"overallScore","value":10},
            {"kind":"ne","path":"label","value":"87"}
        ]}), &verdict).unwrap());
        // Strict non-coercion and strict operand types fail deterministically.
        let numeric_on_string = evaluate_predicate(
            &json!({"kind":"gte","path":"label","value":88}),
            &verdict,
        ).unwrap_err();
        assert!(numeric_on_string.contains("numeric value at path 'label'"), "{numeric_on_string}");
        let string_comparator = evaluate_predicate(
            &json!({"kind":"gte","path":"overallScore","value":"88"}),
            &verdict,
        ).unwrap_err();
        assert!(string_comparator.contains("must be a number"), "{string_comparator}");
        let length_on_number = evaluate_predicate(
            &json!({"kind":"length_eq","path":"overallScore","value":0}),
            &verdict,
        ).unwrap_err();
        assert!(length_on_number.contains("requires an array at path 'overallScore'"), "{length_on_number}");
        let negative_length = evaluate_predicate(
            &json!({"kind":"length_eq","path":"hardVetoes","value":-1}),
            &verdict,
        ).unwrap_err();
        assert!(negative_length.contains("non-negative integer"), "{negative_length}");
        // Operand bounds and nesting depth remain enforced at runtime.
        assert!(
            evaluate_predicate(&json!({"kind":"all","operands":[]}), &verdict)
                .unwrap_err()
                .contains("1..=8")
        );
        let mut nested = json!({"kind":"always"});
        for _ in 0..5 {
            nested = json!({"kind":"not","operand":nested});
        }
        assert!(
            evaluate_predicate(&nested, &verdict)
                .unwrap_err()
                .contains("4 levels")
        );
    }

    fn callable_artifact_binding() -> crate::runtime::tool_loop::StoredFileToolBindingV1 {
        crate::runtime::tool_loop::StoredFileToolBindingV1 {
            file_access_version: None,
            options: Default::default(),
            capability_id: "tool.artifact.read".into(),
            provider_name: "artifact_read".into(),
            description: "Read the produced artifact".into(),
            input_schema: json!({"type":"object","properties":{}}),
            configuration: json!({}),
            configuration_hash: "hash.artifact.read".into(),
            limit: crate::runtime::tool_loop::StoredFileToolLimitV1::Context {
                maximum_bytes: 4096,
            },
            secret: None,
            requires_approval: false,
            internal_id: String::new(),
        }
    }

    struct FreshToolProvider {
        tool_requests: Arc<Mutex<Vec<ModelToolRequestV1>>>,
        text_requests: Arc<Mutex<Vec<Value>>>,
    }

    impl ProviderEnginePortV1 for FreshToolProvider {
        fn binding_id(&self) -> &str {
            "binding.loop"
        }
        fn version_hash(&self) -> &str {
            "hash.loop"
        }
        fn execute(
            &self,
            request: &ModelRequestV1,
            emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
        ) -> Result<ProviderAcceptanceV1, ProviderError> {
            self.text_requests
                .lock()
                .expect("text requests")
                .push(request.input.clone());
            let rendered = serde_json::to_string(&request.input).unwrap_or_default();
            let reply = if rendered.contains("PRODUCER_INSTRUCTIONS") {
                "PRODUCER-ARTIFACT-42".to_owned()
            } else {
                "unexpected-text-request".to_owned()
            };
            emit(ModelEventV1::AssistantOutput(reply))?;
            emit(ModelEventV1::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache: Default::default(),
            })?;
            Ok(ProviderAcceptanceV1::Accepted)
        }
        fn execute_tool_turn_cancellable(
            &self,
            request: &ModelToolRequestV1,
            _: &CancellationToken,
            emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
        ) -> Result<ProviderAcceptanceV1, ProviderError> {
            self.tool_requests
                .lock()
                .expect("tool requests")
                .push(request.clone());
            if request.exchanges.is_empty() {
                emit(ModelToolEventV1::ToolCall {
                    call: ModelToolCallV1 {
                        call_id: "read1".into(),
                        provider_call_id: Some("read1".into()),
                        capability_id: "tool.artifact.read".into(),
                        name: "artifact_read".into(),
                        arguments: json!({}),
                        provider_context: None,
                    },
                })?;
            } else {
                emit(ModelToolEventV1::AssistantOutput {
                    text: "FRESH-TOOL-FINAL".into(),
                })?;
            }
            emit(ModelToolEventV1::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache: Default::default(),
            })?;
            Ok(ProviderAcceptanceV1::Accepted)
        }
    }

    #[test]
    fn fresh_context_agent_with_declared_tools_is_isolated_and_passes_output_downstream() {
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"producer.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions":"PRODUCER_INSTRUCTIONS"
                }},
                {"id":"judge.1","type":"agent","configuration":{
                    "modelTierId":"tier:balanced",
                    "toolIds":["tool.artifact.read"],
                    "freshContext":true,
                    "instructions":"JUDGE_TOOL_INSTRUCTIONS"
                }},
                {"id":"out.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"producer.1"},
                {"id":"e2","source":"producer.1","target":"judge.1"},
                {"id":"e3","source":"judge.1","target":"out.1"},
                {"id":"e4","source":"out.1","target":"wait.1"}
            ]
        });
        let compiled =
            compile_graph_pass(&document, &[callable_artifact_binding()]).expect("compiled graph");
        let tool_requests = Arc::new(Mutex::new(Vec::new()));
        let text_requests = Arc::new(Mutex::new(Vec::new()));
        let gateway = FrozenModelGateway::new(vec![Box::new(FreshToolProvider {
            tool_requests: tool_requests.clone(),
            text_requests: text_requests.clone(),
        })]).with_image_resolver(Arc::new(FixedImageResolver));
        let conversation = vec![
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-HISTORY-PRIVATE".into(),
                images: vec![
                    serde_json::from_value(attachment('b', "ambient.png")).unwrap(),
                ],
            },
            WorkflowMessageV1 {
                role: "assistant".into(),
                content: "CHAT-ASSISTANT-PRIVATE".into(),
                images: Vec::new(),
            },
            WorkflowMessageV1 {
                role: "user".into(),
                content: "CHAT-LATEST-PRIVATE".into(),
                images: Vec::new(),
            },
        ];
        let outcome = execute_graph_pass_observed(
            &compiled,
            &conversation,
            GraphPassBudgetV1 {
                maximum_timeout_recoveries: 1,
                maximum_tool_output_bytes: 65_536,
            },
            &gateway,
            &GuardAuthority,
            &StableId::parse("invocation.fresh-tools.test").expect("invocation id"),
            "request.fresh-tools",
            "chat.fresh-tools",
            "run.fresh-tools",
            "binding.loop",
            "hash.loop",
            1_788_854_400_000,
            u64::MAX,
            None,
            None,
            None,
            &CancellationToken::default(),
            None,
        );
        assert_eq!(outcome.status, GraphPassStatusV1::Succeeded, "{:?}", outcome.error);
        assert_eq!(outcome.assistant_text.as_deref(), Some("FRESH-TOOL-FINAL"));
        let completed_judge = outcome
            .activity
            .iter()
            .find(|activity| activity.node_id == "judge.1" && activity.status == "completed")
            .expect("judge activity recorded");
        assert_eq!(
            completed_judge.output,
            Some(Value::String("FRESH-TOOL-FINAL".to_owned()))
        );
        assert_eq!(activity_count(&outcome, "out.1", "completed"), 1);

        let requests = tool_requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "tool loop ran tool then final answer");
        for (index, request) in requests.iter().enumerate() {
            assert!(
                request.context_messages.is_empty(),
                "fresh judge request {index} must have no injected context"
            );
            assert_eq!(request.tools.len(), 1);
            assert_eq!(request.tools[0].capability_id, "tool.artifact.read");
            assert_eq!(request.tools[0].name, "artifact_read");
            let rendered = serde_json::to_string(request).unwrap_or_default();
            assert!(rendered.contains("JUDGE_TOOL_INSTRUCTIONS"));
            assert!(rendered.contains("PRODUCER-ARTIFACT-42"));
            for forbidden in [
                "CHAT-HISTORY-PRIVATE",
                "CHAT-ASSISTANT-PRIVATE",
                "CHAT-LATEST-PRIVATE",
                "PRODUCER_INSTRUCTIONS",
                "project-secret",
                "ambient.png",
                "ambient context preparation",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "fresh judge request {index} leaked '{forbidden}': {rendered}"
                );
            }
        }
        assert_eq!(requests[0].exchanges.len(), 0);
        assert_eq!(requests[1].exchanges.len(), 1);
        assert_eq!(
            requests[1].exchanges[0].results[0].content,
            json!({"artifact": "TOOL-OBSERVED"})
        );
    }

}

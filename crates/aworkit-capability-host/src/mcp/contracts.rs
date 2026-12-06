//! Aworkit-owned contracts for configured Model Context Protocol sessions.

use std::collections::BTreeMap;

use aworkit_protocol::{ProcessGeneration, StableId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// The configured transport class. It does not imply any isolation strength.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKindV1 {
    Stdio,
    StreamableHttp,
}

/// Exact core-attested server identity admitted to one host generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerManifestV1 {
    pub server_id: StableId,
    pub adapter_version: String,
    pub binding_hash: String,
    pub host_generation: ProcessGeneration,
    pub configured: bool,
    pub enabled: bool,
    pub core_attested: bool,
    pub transport: McpTransportKindV1,
    pub minimum_protocol_version: u16,
    pub maximum_protocol_version: u16,
    pub maximum_in_flight: usize,
    pub maximum_progress_events: usize,
    pub secret_slots: Vec<String>,
    pub workspace_roots: Vec<String>,
}

/// Features actually negotiated with the server, never inferred from config.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpFeatureSetV1 {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
    pub progress: bool,
    pub cancellation: bool,
}

/// A discovered callable entry with the schema identity frozen at initialization.
/// The schema and description are retained so an owning core can build exact
/// model-facing tool definitions without a second discovery round trip.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpToolDescriptorV1 {
    pub name: String,
    pub input_schema_hash: String,
    pub side_effect_known_read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotationsV1>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub input_schema: Value,
}

/// Server claims used for approval routing, never proof of side-effect freedom.
/// Missing hints remain distinct from explicitly supplied boolean values.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpToolAnnotationsV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
}

impl McpToolAnnotationsV1 {
    pub fn permits_approval_free_call(&self) -> bool {
        self.read_only_hint == Some(true) && self.destructive_hint == Some(false)
    }
}

/// Runtime discovery evidence. It is not canonical configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpCatalogV1 {
    pub tools: Vec<McpToolDescriptorV1>,
    pub resources: Vec<String>,
    pub prompts: Vec<String>,
}

/// Bounded initialize request sent after exact attestation checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpInitializeRequestV1 {
    pub server_id: StableId,
    pub host_generation: ProcessGeneration,
    pub minimum_protocol_version: u16,
    pub maximum_protocol_version: u16,
}

/// Server-negotiated protocol and catalog snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpInitializeResponseV1 {
    pub server_id: StableId,
    pub protocol_version: u16,
    pub features: McpFeatureSetV1,
    pub catalog: McpCatalogV1,
}

/// Exact discovery snapshot retained for the lifetime of one session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpCapabilitySnapshotV1 {
    pub server_id: StableId,
    pub host_generation: ProcessGeneration,
    pub binding_hash: String,
    pub protocol_version: u16,
    pub features: McpFeatureSetV1,
    pub catalog: McpCatalogV1,
    pub catalog_hash: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCallKindV1 {
    Tool,
    Resource,
    Prompt,
}

/// An approved MCP operation pinned to the discovery schema seen at initialize.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpCallV1 {
    pub invocation_id: StableId,
    pub kind: McpCallKindV1,
    pub name: String,
    pub expected_schema_hash: Option<String>,
    pub arguments: Value,
    /// Set only when continuing a call the server suspended with
    /// `input_required`. The invocation id is then new — the continuation is a
    /// distinct dispatch — while `request_state` binds it to the suspended call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<McpInputResumeV1>,
}

/// Source-provided progress retained in exact sequence order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProgressV1 {
    pub sequence: u64,
    pub message: String,
}

/// A successful or known terminal response from the peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpPeerCallResultV1 {
    pub result: Value,
    pub progress: Vec<McpProgressV1>,
}

/// The kind of client-side input a stateless server asked for with a
/// `resultType: "input_required"` result (SEP-2322).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpInputKindV1 {
    /// `roots/list`: answerable from the attested workspace roots.
    Roots,
    /// `sampling/createMessage`: Aworkit never delegates model calls to a server.
    Sampling,
    /// `elicitation/create`: needs an interactive user decision.
    Elicitation,
    /// A request kind this client does not implement.
    Other,
}

/// One labelled value a server offered for a choice-shaped elicitation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpInputOptionV1 {
    pub value: String,
    pub label: String,
}

/// One request inside a `resultType: "input_required"` result, projected into
/// the shapes an owning core can put in front of a user.
///
/// The projection is deliberately narrower than JSON Schema: a single enum
/// property becomes labelled `choices`, a single string property becomes free
/// text, and anything else keeps only its message so a caller can explain why
/// it cannot be asked rather than silently dropping the request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpInputRequestV1 {
    /// Server-assigned key. Answers are returned under exactly this key.
    pub id: String,
    pub kind: McpInputKindV1,
    /// The server's own bounded, redacted wording.
    pub message: String,
    /// Schema property the answer belongs to, when the projection identified one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<McpInputOptionV1>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_free_text: bool,
}

/// A server request for input that ended one exchange.
///
/// `request_state` is the opaque continuation handle the server minted. It is
/// echoed back verbatim by an explicit resume and is never interpreted here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpPendingInputV1 {
    pub requests: Vec<McpInputRequestV1>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_state: Option<String>,
}

/// One continuation of a suspended invocation.
///
/// A resume is not a retry: it carries the client results the server asked for
/// and the exact `requestState` it minted, so the server can finish the call it
/// already started instead of performing it twice.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpInputResumeV1 {
    /// Exact `ClientResult` JSON per `inputRequests` key.
    pub responses: BTreeMap<String, Value>,
    /// The opaque handle from [`McpPendingInputV1::request_state`], verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_state: Option<String>,
}

/// Dispatch evidence attached to transport failures and disconnects.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpDispatchMilestoneV1 {
    DefinitelyNotStarted,
    Started,
    Unknown,
}

/// Normalized transport failure without transport-native error objects.
#[derive(Clone, Debug, Eq, Error, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[error("{code}: {message}")]
pub struct McpPeerErrorV1 {
    pub code: String,
    pub message: String,
    pub dispatch: McpDispatchMilestoneV1,
    pub transport_lost: bool,
    /// Present only when a stateless server ended the exchange by asking for
    /// input this client cannot produce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_input: Option<McpPendingInputV1>,
}

/// Evidence returned for a cancellation control request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpCancellationEvidenceV1 {
    ConfirmedBeforeEffect,
    ConfirmedAfterStart,
    Unsupported,
    Unknown,
}

/// Non-terminal acknowledgement from the reserved cancellation control path.
/// The invocation itself remains the sole producer of a terminal outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpCancellationReceiptV1 {
    pub invocation_id: StableId,
    pub evidence: McpCancellationEvidenceV1,
    pub protocol: McpProtocolEvidenceV1,
}

/// Runtime protocol evidence suitable for redacted diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpProtocolEvidenceV1 {
    pub server_id: StableId,
    pub protocol_version: u16,
    pub catalog_hash: String,
    pub reconnect_count: u32,
    pub transport_lost: bool,
    pub definitely_not_started: bool,
}

/// Current local lifecycle facts without transport-native handles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpSessionHealthV1 {
    pub server_id: StableId,
    pub host_generation: ProcessGeneration,
    pub degraded: bool,
    pub closing: bool,
    pub retired: bool,
    pub reconnecting: bool,
    pub in_flight: usize,
    pub maximum_in_flight: usize,
    pub settled_invocations: usize,
    pub maximum_settled_invocations: usize,
    pub reconnect_count: u32,
    pub reconnect_budget: u32,
}

/// Result plus conservative effect classification from the host normalizer.
#[derive(Clone, Debug, PartialEq)]
pub struct McpCallOutcomeV1 {
    pub result: Option<Value>,
    pub progress: Vec<McpProgressV1>,
    pub outcome: crate::CapabilityOutcomeV1,
    pub evidence: McpProtocolEvidenceV1,
    /// Server-requested input that ended the call without a result.
    pub pending_input: Option<McpPendingInputV1>,
}

/// Forwarding metadata exposed to external-agent adapters only when negotiated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForwardableMcpSetV1 {
    pub servers: BTreeMap<String, McpCapabilitySnapshotV1>,
}

/// Replaceable stdio/HTTP peer boundary. Implementations own transport objects;
/// the session manager owns all identity, replay, and effect policy.
pub trait McpPeerPort: Send + Sync {
    fn initialize(
        &self,
        manifest: &McpServerManifestV1,
        request: &McpInitializeRequestV1,
    ) -> Result<McpInitializeResponseV1, McpPeerErrorV1>;

    fn initialize_cancellable(
        &self,
        manifest: &McpServerManifestV1,
        request: &McpInitializeRequestV1,
        _cancellation: &crate::CancellationToken,
    ) -> Result<McpInitializeResponseV1, McpPeerErrorV1> {
        self.initialize(manifest, request)
    }

    fn invoke(
        &self,
        manifest: &McpServerManifestV1,
        call: &McpCallV1,
    ) -> Result<McpPeerCallResultV1, McpPeerErrorV1>;

    /// Production peers can interrupt the local wait independently of the server.
    fn invoke_cancellable(
        &self,
        manifest: &McpServerManifestV1,
        call: &McpCallV1,
        _cancellation: &crate::CancellationToken,
    ) -> Result<McpPeerCallResultV1, McpPeerErrorV1> {
        self.invoke(manifest, call)
    }

    fn cancel(
        &self,
        manifest: &McpServerManifestV1,
        invocation_id: &StableId,
    ) -> Result<McpCancellationEvidenceV1, McpPeerErrorV1>;

    fn close(&self, manifest: &McpServerManifestV1) -> Result<(), McpPeerErrorV1>;
}

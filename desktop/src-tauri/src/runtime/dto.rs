use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use super::semantic_events::CoreEventEnvelope;
use super::settings_v2::{
    McpServerConfigurationV2, ProviderConfigurationV2, SettingsConfigurationV2, WorkspaceKindV2,
};

/// Default stream mode for projections written before Residents existed.
fn chat_mode() -> String {
    "chat".into()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCommandInput {
    pub schema_version: u16,
    pub command_id: String,
    pub expected_version: u64,
    pub action: String,
    pub target_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCommandReceipt {
    pub command_id: String,
    pub accepted: bool,
    pub current_version: u64,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_mutation: Option<CredentialMutationOutcomeV2>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialMutationOperationV2 {
    Create,
    Replace,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialMutationOutcomeV2 {
    pub operation: CredentialMutationOperationV2,
    pub previous_credential_ref: Option<String>,
    pub fresh_credential_ref: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatProjectionDto {
    #[serde(default)]
    pub approval_mode: super::approvals::ApprovalMode,
    pub chat_id: String,
    pub run_id: String,
    /// `chat` for an ordinary Chat, `resident` for a Resident Run. Older
    /// projections omit it and are read as ordinary Chats.
    #[serde(default = "chat_mode")]
    pub mode: String,
    pub title: String,
    pub scope: String,
    pub workflow_id: Option<String>,
    pub workflow_name: Option<String>,
    pub branch: Option<String>,
    pub project_id: Option<String>,
    pub phase: String,
    pub locked_workflow: bool,
    pub queued_inputs: Vec<String>,
    pub expected_version: u64,
    pub disabled_reason: Option<String>,
    pub recovery_pending: bool,
    /// The selections the host resolves for a New Chat that chooses nothing
    /// itself, published so an unstarted Chat's composer opens on the same
    /// workflow and project the Run would actually use.
    pub remembered_workflow_id: Option<String>,
    pub remembered_project_id: Option<String>,
}

/// Sidebar-safe summary of one durable Chat stream. Deleted Chats are
/// tombstoned in the canonical history index and never enter this projection.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatHistoryEntryDto {
    pub chat_id: String,
    pub run_id: String,
    /// `chat` or `resident`; defaults to `chat` for older projections.
    #[serde(default = "chat_mode")]
    pub mode: String,
    /// Present only for a Resident row, so the shell can render Residents
    /// separately without a second list surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<super::resident::ResidentChatSummaryDto>,
    pub title: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub phase: String,
    pub pinned: bool,
    pub parent_chat_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// One saved project that the native workflow runtime can select
/// before its first input. Paths stay behind the trusted native boundary.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectChoiceDto {
    pub project_id: String,
    pub name: String,
    pub workspace_kind: WorkspaceKindV2,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRecordDto {
    pub id: String,
    pub category: String,
    pub label: String,
    pub state: String,
    pub value: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_window: Option<ChatEventWindow>,
    #[serde(default)]
    pub active_chat_ids: Vec<String>,
    /// Frozen model metadata for context inspection, including legacy Chats.
    pub context_model: Option<ContextModelDto>,
    pub version: u64,
    pub through_sequence: u64,
    pub reducer_version: String,
    pub state_hash: String,
    pub chat: ChatProjectionDto,
    pub history: Vec<ChatHistoryEntryDto>,
    pub projects: Vec<ProjectChoiceDto>,
    pub evidence: Vec<EvidenceRecordDto>,
    pub events: Vec<CoreEventEnvelope>,
    /// Authoritative catalog of this Chat's delegated children, derived from
    /// the durable child frames so a restart reports a child that was running
    /// as interrupted instead of claiming it still runs.
    #[serde(default)]
    pub subagents: Vec<SubagentChildSummaryDto>,
}

/// One delegated child of the current Chat as the desktop renders it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentChildSummaryDto {
    pub child_id: String,
    pub kind: String,
    pub status: String,
    pub running: bool,
    pub depth: u32,
    /// Delegating Agent node that owns this child's scope.
    pub node_id: String,
    pub parent_invocation_id: String,
    /// The delegating tool call that spawned this child, when known.
    #[serde(default)]
    pub parent_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_child_id: Option<String>,
    pub task: String,
    pub context_text: String,
    pub final_text: String,
    pub model_turns: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub head_revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// A contiguous loaded range plus exact support for spans crossing its edge.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatEventWindow {
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub head_sequence: u64,
    pub has_more: bool,
    pub supporting_events: Vec<CoreEventEnvelope>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatEventPage {
    pub window: ChatEventWindow,
    pub events: Vec<CoreEventEnvelope>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextModelDto {
    pub name: String,
    pub context_window: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderCommitInput {
    pub base_url: String,
    pub model: String,
    pub credential_action: String,
    pub api_key: Option<Zeroizing<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsCommitInput {
    pub command_id: String,
    pub expected_version: u64,
    pub appearance: String,
    pub portable_history_enabled: bool,
    pub provider: ProviderCommitInput,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettingsSnapshot {
    pub base_url: String,
    pub model: String,
    pub credential_configured: bool,
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    pub version: u64,
    pub appearance: String,
    pub portable_history_enabled: bool,
    pub project_roots: Vec<String>,
    pub provider: ProviderSettingsSnapshot,
}

/// Secret-free projection of one provider's latest runtime health.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderHealthSnapshotV2 {
    pub provider_id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Full canonical Settings v2 projection with its optimistic-lock version.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsV2Snapshot {
    #[serde(default)]
    pub tool_plugin_directory: String,
    #[serde(default)]
    pub tool_plugins: Vec<super::tool_registry::discovery::DiscoveredToolPlugin>,
    pub version: u64,
    pub schema_version: u16,
    pub settings: SettingsConfigurationV2,
    pub provider_health: Vec<ProviderHealthSnapshotV2>,
    /// Live task state of the configured MCP servers (running/starting/failed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_runtime: Vec<McpServerRuntimeStatusV2>,
}

/// Secret-free live task state for one configured MCP server.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerRuntimeStatusV2 {
    pub server_id: String,
    /// stopped, starting, running, degraded or failed.
    pub state: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub in_flight: u32,
    pub tool_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_millis: Option<u64>,
}

/// Version-checked full-document Settings v2 save command.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsV2CommitInput {
    pub command_id: String,
    pub expected_version: u64,
    pub settings: SettingsConfigurationV2,
}

/// Dedicated version-checked registration of one saved inert discovery.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionRegisterInputV2 {
    pub command_id: String,
    pub expected_version: u64,
    pub extension_id: String,
}

/// Write-only credential create/replace command. Secret field values are
/// zeroized and never appear in a response or canonical JSON document.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialStoreInputV2 {
    pub command_id: String,
    pub expected_version: u64,
    #[serde(default)]
    pub replace_credential_ref: Option<String>,
    pub label: String,
    pub kind: String,
    #[serde(default)]
    pub bound_provider_id: Option<String>,
    #[serde(default)]
    pub bound_endpoint: Option<String>,
    pub fields: BTreeMap<String, Zeroizing<String>>,
}

/// Version-checked deletion of one unreferenced credential record.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialDeleteInputV2 {
    pub command_id: String,
    pub expected_version: u64,
    pub credential_ref: String,
}

/// Secret-safe provider connection test against the current unsaved draft.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderProbeRequestV2 {
    pub provider: ProviderConfigurationV2,
    pub model_id: String,
    #[serde(default)]
    pub replacement_credential: Option<Zeroizing<String>>,
    pub use_stored_credential: bool,
    pub draft_fingerprint: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderProbeResultV2 {
    pub ok: bool,
    pub message: String,
    pub provider_id: String,
    pub model_id: Option<String>,
    pub remote_model_id: Option<String>,
    pub latency_millis: u64,
    pub draft_fingerprint: String,
}

/// Model discovery request against an unsaved provider draft.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelDiscoveryRequestV2 {
    pub provider: ProviderConfigurationV2,
    #[serde(default)]
    pub replacement_credential: Option<Zeroizing<String>>,
    pub use_stored_credential: bool,
    pub draft_fingerprint: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscoveredModelV2 {
    pub remote_id: String,
    pub name: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelDiscoveryResultV2 {
    pub provider_id: String,
    pub draft_fingerprint: String,
    pub models: Vec<DiscoveredModelV2>,
    pub message: String,
}

/// Real MCP discovery request against one unsaved server draft. Credential
/// values remain in the operating-system store and are referenced opaquely by
/// the transport bindings contained in `server`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProbeRequestV2 {
    pub server: McpServerConfigurationV2,
    pub draft_fingerprint: String,
}

/// Features actually negotiated with the MCP server during initialization.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProbeFeaturesV2 {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
    pub progress: bool,
    pub cancellation: bool,
}

/// Secret-free evidence from one completed real MCP connection and discovery.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProbeResultV2 {
    #[serde(default)]
    pub tools: Vec<super::tool_registry::McpToolConfiguration>,
    pub server_id: String,
    pub protocol_version: String,
    pub features: McpProbeFeaturesV2,
    pub tool_names: Vec<String>,
    pub resource_names: Vec<String>,
    pub prompt_names: Vec<String>,
    pub binding_hash: String,
    pub catalog_hash: String,
    pub latency_millis: u64,
    pub draft_fingerprint: String,
    pub message: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderTestInput {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<Zeroizing<String>>,
    pub use_stored_credential: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTestResult {
    pub ok: bool,
    pub message: String,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowCommitInput {
    pub command_id: String,
    pub expected_version: u64,
    pub document: Value,
    /// Optional library target; defaults to the saved library default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSnapshot {
    pub version: u64,
    pub document: Value,
    pub editable: bool,
    /// The trusted core's verdict for this saved document: whether it can start
    /// a Chat now, the one rule that refuses it, and the fix that clears it.
    ///
    /// The same catalog and readiness rules the start command enforces, exposed
    /// so the composer gates Send on the workflow the user selected — never on
    /// the library default — and so the editor can say why a saved document it
    /// just accepted cannot run. Absent when the caller did not ask the core
    /// (the documents layer has no settings or capability view to judge with).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_verdict: Option<WorkflowExecutionVerdictV1>,
}

/// The core's execution verdict for one saved workflow document.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowExecutionVerdictV1 {
    pub executable: bool,
    /// The single core rule that refused the document, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// The fix that clears the refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEntryDto {
    pub id: String,
    pub name: String,
    pub version: u64,
    pub editable: bool,
    #[serde(rename = "default")]
    pub is_default: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowLibrarySnapshot {
    pub version: u64,
    pub default_workflow_id: String,
    pub entries: Vec<WorkflowEntryDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowCreateInput {
    pub command_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowSaveAsInput {
    pub command_id: String,
    pub name: String,
    /// The complete document to store as a new named workflow.
    pub document: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowTargetInput {
    pub command_id: String,
    pub workflow_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowRenameInput {
    pub command_id: String,
    pub workflow_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowDuplicateInput {
    pub command_id: String,
    pub workflow_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowCreateReceipt {
    pub command_id: String,
    pub accepted: bool,
    pub current_version: u64,
    pub workflow_id: String,
}

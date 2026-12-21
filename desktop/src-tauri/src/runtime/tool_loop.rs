//! Frozen project-file authority used by the desktop Agent tool loop.
//!
//! Model output is treated only as an invocation proposal. This module binds
//! that proposal to the Run's immutable workspace and tool Settings, sends it
//! through the durable trusted-core broker, then executes it behind the
//! authenticated capability-host gateway. Read/search outcomes are durably
//! settled before they can be returned to the provider.

pub(crate) mod bundled_skills;
#[cfg(test)]
mod bundled_skills_tests;
mod comfyui_media;
#[cfg(test)]
mod comfyui_tests;
mod comfyui_tool;
#[path = "compaction/runtime.rs"]
mod context_compaction;
mod file_access;
mod file_edit_miss;
mod file_operations;
pub(crate) mod filesystem_permissions;
mod goal;
mod image_tools;
mod line_endings;
pub(crate) mod question;
#[path = "compression/runtime.rs"]
mod result_compression;
pub(crate) mod skills;
#[cfg(test)]
mod skills_tests;
mod state_context;
mod web;
#[path = "workspace_instructions/mod.rs"]
pub(crate) mod workspace_instructions;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) mod approval_policy;
mod jobs;
mod mcp_approval;
pub(crate) mod subagent;

use aworkit_capability_host::{
    AdmissionReceipt, AdmittedInvocationDispatcherV1, ApprovedInvocationEnvelopeV1,
    BuiltInProcessTools, CancellationToken, CapabilityDescriptor, CapabilityHost, CapabilityKind,
    FileAuthority, FileGrepRequestV1, FileLinesRequestV1, FileListRequestV1, FileReadRequestV1,
    FileSearchRequestV1, FileWriteRequestV1, FrozenModelGateway, HostToolLimitsV1,
    InjectionTargetV1, McpCallKindV1, McpCallOutcomeV1, McpCallV1, McpInputKindV1,
    McpInputResumeV1, McpPendingInputV1, McpServerManifestV1, ModelAssistantContentV1,
    ModelToolCallV1, ModelToolContextV1, ModelToolDefinitionV1, ModelToolExchangeV1,
    ModelToolResultV1, NativeProcessPort, OutcomeDispositionV1, ProjectFiles, PythonInvocationV1,
    RedeemLeaseRequestV1 as HostRedeemLeaseRequestV1, SecretDeliveryV1 as HostSecretDeliveryV1,
    SecretFieldPlanV1, SecretLeaseClientV1, SecretLeaseHandleV1, SecretMaterializationError,
    SecretMaterializationPlanV1, SecretMaterializer, ShellInvocationV1, SideEffectClass,
    ToolAuthorityModeV1, WebSearchBackendV1, WebSearchConfigurationV1, WebSearchFreshnessModeV1,
    WebSearchProviderTierV1, WebTools,
};
use aworkit_local_store::{CommitBatch, Deduplication, Event, LocalHistoryStore, StoreError};
use aworkit_protocol::{ProcessGeneration, SchemaVersion, StableId};
use aworkit_trusted_core::{
    ApprovalChallengeV1, ApprovalRequirement, ApprovalResponseV1, ApprovedDispatchV1,
    ApprovedHostDispatchPortV1, AuthorityManifest, AuthorityManifestV1, BrokerDecisionV1,
    BrokerError, CapabilityBinding, CapabilityBindingV1, CommittedWorkerResultPortV1,
    CredentialMetadataV1, CredentialRef, DeliveryAcceptanceV1, DurableInvocationBroker,
    InvocationLeasePortV1, InvocationLedgerEventV1, InvocationLedgerPortV1,
    PlatformCredentialStorePort, ProjectCoordinator,
    RedeemLeaseRequestV1 as CoreRedeemLeaseRequestV1, ScopedLeaseRequestV1, SecretBroker,
    WorkerInvocationProposalV1, WorkerResultOutboxV1, WorkspaceBindingV1,
    is_definitely_not_started_settlement_v1,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use aworkit_capability_host::telegram::{
    MAX_MESSAGE_UNITS, ReqwestTransport, TelegramApi, redact_secret as redact_telegram_secret,
    utf16_len as telegram_utf16_len,
};

use super::{
    PROJECT_FILE_READ_MAXIMUM_BYTES_V1, PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1,
    WEB_SEARCH_MAXIMUM_RESULTS_V1,
    mcp_tools::{
        MCP_ADAPTER_ID, MCP_ADAPTER_VERSION, MCP_CAPABILITY_PREFIX, MCP_SCOPE, McpToolRuntimeV1,
        mcp_fallback_label, mcp_provider_name, portable_frozen_name, split_mcp_capability,
    },
    model_tool_loop::{
        ModelToolInvocationPortV1, PROVIDER_TIMEOUT_RECOVERIES_V1, SettledModelToolCallV1,
        ToolInvokeV1, execute_model_tool_loop_v1,
    },
    pipeline::{CoreAuthenticationKey, LocalInvocationLedger, WorkflowPipelineError},
    project_scope::revalidate_git_branch,
    run_events::RunEventStream,
};

pub(crate) const FILE_TOOL_ADAPTER_VERSION: &str = "1.0.0";
const TODO_TOOL_ADAPTER_VERSION: &str = "1.1.0";
const WEB_SEARCH_TOOL_ADAPTER_VERSION: &str = "2.1.0";
const WEB_SEARCH_API_KEY_SECRET_SLOT: &str = "api_key";
/// The one field of the Telegram bot credential a notification redeems.
const TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT: &str = "token";
/// Most characters one notification message may carry. Below Telegram's 4096
/// UTF-16 unit bound so the urgent marker still fits an ASCII-length message.
const MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS: usize = 4000;
pub(crate) const FILE_READ_CAPABILITY_ID: &str = "tool.files.read";
pub(crate) const FILE_SEARCH_CAPABILITY_ID: &str = "tool.files.search";
pub(crate) const FILE_LIST_CAPABILITY_ID: &str = "tool.files.list";
pub(crate) const FILE_GREP_CAPABILITY_ID: &str = "tool.files.grep";
pub(crate) const FILE_EDIT_CAPABILITY_ID: &str = "tool.files.edit";
pub(crate) const FILE_WRITE_CAPABILITY_ID: &str = "tool.files.write";
pub(crate) const SHELL_CAPABILITY_ID: &str = "tool.shell.host";
pub(crate) const PYTHON_CAPABILITY_ID: &str = "tool.python.host";
pub(crate) const TODO_CAPABILITY_ID: &str = "tool.todo";
pub(crate) const GOAL_CAPABILITY_ID: &str = "tool.goal";
pub(crate) const ASK_USER_CAPABILITY_ID: &str = "tool.ask_user";
pub(crate) const BROWSE_CAPABILITY_ID: &str = "tool.browse";
pub(crate) const SKILL_CAPABILITY_ID: &str = "tool.skill";
pub(crate) const WEB_SEARCH_CAPABILITY_ID: &str = "tool.web_search";
pub(crate) const WEB_FETCH_CAPABILITY_ID: &str = "tool.web_fetch";
pub(crate) const WEB_EXTRACT_CAPABILITY_ID: &str = "tool.web_extract";
/// One-way notification through the system Aworkit Telegram bot. The tool owns
/// no recipient of its own: the chat id is frozen from Settings at freeze, so a
/// model can never choose who receives a message.
pub(crate) const TELEGRAM_NOTIFY_CAPABILITY_ID: &str = "tool.telegram.notify";
const FILE_READ_PROVIDER_NAME: &str = "read_file";
const FILE_SEARCH_PROVIDER_NAME: &str = "search_file";
const FILE_LIST_PROVIDER_NAME: &str = "list_files";
const FILE_GREP_PROVIDER_NAME: &str = "grep_files";
const FILE_EDIT_PROVIDER_NAME: &str = "edit_file";
const FILE_WRITE_PROVIDER_NAME: &str = "write_file";
const SHELL_PROVIDER_NAME: &str = "shell";
const PYTHON_PROVIDER_NAME: &str = "python";
const TODO_PROVIDER_NAME: &str = "todo";
const GOAL_PROVIDER_NAME: &str = "goal";
const ASK_USER_PROVIDER_NAME: &str = "ask_user";
const BROWSE_PROVIDER_NAME: &str = "browse";
const WEB_SEARCH_PROVIDER_NAME: &str = "web_search";
const WEB_FETCH_PROVIDER_NAME: &str = "web_fetch";
const WEB_EXTRACT_PROVIDER_NAME: &str = "web_extract";
const TELEGRAM_NOTIFY_PROVIDER_NAME: &str = "notify";
const FILE_READ_ADAPTER_ID: &str = "adapter.project-files.read";
const FILE_SEARCH_ADAPTER_ID: &str = "adapter.project-files.search";
const FILE_LIST_ADAPTER_ID: &str = "adapter.project-files.list";
const FILE_GREP_ADAPTER_ID: &str = "adapter.project-files.grep";
const FILE_EDIT_ADAPTER_ID: &str = "adapter.project-files.edit";
const FILE_WRITE_ADAPTER_ID: &str = "adapter.project-files.write";
const SHELL_ADAPTER_ID: &str = "adapter.host-tools.shell";
const PYTHON_ADAPTER_ID: &str = "adapter.host-tools.python";
const TODO_ADAPTER_ID: &str = "adapter.run-tools.todo";
const GOAL_ADAPTER_ID: &str = "adapter.run-tools.goal";
const ASK_USER_ADAPTER_ID: &str = "adapter.run-tools.ask-user";
const BROWSE_ADAPTER_ID: &str = "adapter.run-tools.browse";
const WEB_SEARCH_ADAPTER_ID: &str = "adapter.web-tools.search";
const WEB_FETCH_ADAPTER_ID: &str = "adapter.web-tools.fetch";
const WEB_EXTRACT_ADAPTER_ID: &str = "adapter.web-tools.extract";
const TELEGRAM_NOTIFY_ADAPTER_ID: &str = "adapter.telegram.notify";
const FILE_READ_SCOPE: &str = "project.read";
const FILE_SEARCH_SCOPE: &str = "project.search";
const FILE_LIST_SCOPE: &str = "project.list";
const FILE_GREP_SCOPE: &str = "project.grep";
const FILE_EDIT_SCOPE: &str = "project.edit";
const FILE_WRITE_SCOPE: &str = "project.write";
const SHELL_SCOPE: &str = "host.shell";
const PYTHON_SCOPE: &str = "host.python";
const TODO_SCOPE: &str = "run.todo";
const GOAL_SCOPE: &str = "run.goal";
const ASK_USER_SCOPE: &str = "run.question";
const BROWSE_SCOPE: &str = "run.browse";
const WEB_SEARCH_SCOPE: &str = "web.search";
const WEB_FETCH_SCOPE: &str = "web.fetch";
const WEB_EXTRACT_SCOPE: &str = "web.extract";
const TELEGRAM_NOTIFY_SCOPE: &str = "telegram.notify";
const TOOL_RECORD_CHAT_ID: &str = "pipeline.tool-invocations";
const TOOL_BROKER_CHAT_ID: &str = "broker.tool-invocations";
const TOOL_HOST_DESTINATION: &str = "aworkit.capability-host.tools";
const TOOL_WORKER_DESTINATION: &str = "aworkit.workflow-worker.tools";
const STORE_BRANCH_ID: &str = "main";
#[cfg(test)]
const TOOL_NODE_TYPE: &str = "agent";
// A human decision can survive an overnight pause. Tool execution still uses
// its own frozen timeout and revalidates workspace/arguments at dispatch.
const TOOL_APPROVAL_TTL_MILLIS: u64 = 24 * 60 * 60 * 1000;
const MAXIMUM_TOOL_PAYLOAD_BYTES: usize = 256 * 1024;
pub(crate) const MAXIMUM_TOOL_RESULT_BYTES: usize = 512 * 1024;
const MAXIMUM_FILE_SEARCH_QUERY_BYTES: usize = 16 * 1024;
const MAXIMUM_ACTIVITY_TEXT_BYTES: usize = 512;
/// Most recently observed files one compaction re-emits as Run state. The list
/// is a reminder, not evidence, so it stays small enough to be cheap.
const TOUCHED_FILE_LIMIT: usize = 24;
pub(crate) const PROJECT_FILE_LIST_MAXIMUM_ENTRIES_V1: u64 = 1000;
pub(crate) const PROJECT_FILE_GREP_MAXIMUM_MATCHES_V1: u64 = 512;
// A whole-project regex walk needs a file budget large enough to reach real
// sources; a small cap reported an incomplete scan as "no matches".
pub(crate) const PROJECT_FILE_GREP_MAXIMUM_FILES_V1: u64 = 20_000;
pub(crate) const PROJECT_FILE_WRITE_MAXIMUM_BYTES_V1: u64 = 1024 * 1024;
pub(crate) const WEB_FETCH_MAXIMUM_DOWNLOAD_BYTES_V1: u64 = 8 * 1024 * 1024;
pub(crate) const WEB_FETCH_MAXIMUM_EXTRACT_BYTES_V1: u64 = 32 * 1024;
pub(crate) const SUBAGENT_CAPABILITY_ID: &str = "tool.subagent";
pub(crate) const SUBAGENT_FORK_CAPABILITY_ID: &str = "tool.subagent_fork";
pub(crate) const SUBAGENT_LIST_CAPABILITY_ID: &str = "tool.subagent_list";
pub(crate) const SUBAGENT_MESSAGE_CAPABILITY_ID: &str = "tool.subagent_message";
pub(crate) const SUBAGENT_CANCEL_CAPABILITY_ID: &str = "tool.subagent_cancel";
/// One-shot delegation to a configured external agent product.
pub(crate) const SUBAGENT_CODEX_CAPABILITY_ID: &str = "tool.subagent_codex";
pub(crate) const SUBAGENT_CLAUDE_CODE_CAPABILITY_ID: &str = "tool.subagent_claude_code";
/// Every delegation and control tool. A child never inherits one: it cannot
/// delegate again and cannot list, message or cancel its own or sibling scopes.
pub(crate) const SUBAGENT_PARENT_TOOL_IDS: [&str; 7] = [
    SUBAGENT_CAPABILITY_ID,
    SUBAGENT_FORK_CAPABILITY_ID,
    SUBAGENT_LIST_CAPABILITY_ID,
    SUBAGENT_MESSAGE_CAPABILITY_ID,
    SUBAGENT_CANCEL_CAPABILITY_ID,
    SUBAGENT_CODEX_CAPABILITY_ID,
    SUBAGENT_CLAUDE_CODE_CAPABILITY_ID,
];
pub(crate) fn is_subagent_tool(capability_id: &str) -> bool {
    SUBAGENT_PARENT_TOOL_IDS.contains(&capability_id)
}
/// Whether this capability delegates to a configured external agent product.
pub(crate) fn is_external_agent_tool(capability_id: &str) -> bool {
    matches!(
        capability_id,
        SUBAGENT_CODEX_CAPABILITY_ID | SUBAGENT_CLAUDE_CODE_CAPABILITY_ID
    )
}
const SUBAGENT_PROVIDER_NAME: &str = "spawn_subagent";
const SUBAGENT_FORK_PROVIDER_NAME: &str = "fork_subagent";
const SUBAGENT_CODEX_PROVIDER_NAME: &str = "spawn_codex_subagent";
const SUBAGENT_CLAUDE_CODE_PROVIDER_NAME: &str = "spawn_claude_code_subagent";
const SUBAGENT_ADAPTER_ID: &str = "adapter.subagent.v1";
const SUBAGENT_SCOPE: &str = "run.subagent";
/// External delegation leaves this machine's workspace for a product process,
/// so it carries its own scope rather than the in-process child scope.
const SUBAGENT_EXTERNAL_SCOPE: &str = "run.subagent.external";
/// Structural delegation bounds frozen into a new Chat. Depth 1 keeps nested
/// delegation unavailable, matching the approved inheritance contract.
pub(crate) const SUBAGENT_DEFAULT_MAXIMUM_DEPTH: u32 = 1;
pub(crate) const SUBAGENT_DEFAULT_MAXIMUM_CHILDREN: u32 = 32;
/// Declared bounds of the inherited parent projection a fork may carry.
pub(crate) const SUBAGENT_DEFAULT_FORK_ITEMS: u32 = 40;
pub(crate) const SUBAGENT_DEFAULT_FORK_BYTES: u32 = 32 * 1024;
const SUBAGENT_MAXIMUM_TASK_BYTES: usize = super::pipeline::MAXIMUM_PROVIDER_REQUEST_BYTES;
const SUBAGENT_MAXIMUM_CONTEXT_BYTES: usize = super::pipeline::MAXIMUM_PROVIDER_REQUEST_BYTES;
// The child Agent keeps the same runaway guard as its parent; the model's
// context window governs its request, not an application ceiling.
const SUBAGENT_MAXIMUM_INPUT_BYTES: usize = super::pipeline::MAXIMUM_PROVIDER_REQUEST_BYTES;
const SUBAGENT_MAXIMUM_OUTPUT_BYTES: usize = usize::MAX;
/// Read-only, approval-free tools a subagent child may invoke. The subagent
/// tool itself is excluded, capping the v1 delegation depth at one.
pub(crate) const SUBAGENT_CHILD_TOOL_IDS: [&str; 12] = [
    "tool.workspace_instructions",
    SKILL_CAPABILITY_ID,
    image_tools::READ,
    FILE_READ_CAPABILITY_ID,
    FILE_SEARCH_CAPABILITY_ID,
    FILE_LIST_CAPABILITY_ID,
    FILE_GREP_CAPABILITY_ID,
    WEB_SEARCH_CAPABILITY_ID,
    WEB_FETCH_CAPABILITY_ID,
    WEB_EXTRACT_CAPABILITY_ID,
    TODO_CAPABILITY_ID,
    "tool.context",
];

/// Approval-free tool ids that settle without a user decision.
pub(crate) fn approval_free_tool_ids() -> BTreeSet<&'static str> {
    BTreeSet::from([
        "tool.workspace_instructions",
        SKILL_CAPABILITY_ID,
        "tool.context",
        jobs::OUTPUT,
        jobs::LIST,
        jobs::STOP,
        image_tools::READ,
        FILE_READ_CAPABILITY_ID,
        FILE_SEARCH_CAPABILITY_ID,
        FILE_LIST_CAPABILITY_ID,
        FILE_GREP_CAPABILITY_ID,
        TODO_CAPABILITY_ID,
        GOAL_CAPABILITY_ID,
        WEB_SEARCH_CAPABILITY_ID,
        WEB_FETCH_CAPABILITY_ID,
        WEB_EXTRACT_CAPABILITY_ID,
        // A notification writes to the one chat paired in Settings and holds no
        // other authority, so it settles without a per-call decision.
        TELEGRAM_NOTIFY_CAPABILITY_ID,
        SUBAGENT_LIST_CAPABILITY_ID,
        SUBAGENT_CANCEL_CAPABILITY_ID,
        // The ComfyUI authoring and memory helpers only read the local catalog
        // or workflow file the user configured, or ask ComfyUI to release
        // memory, so they settle without a decision. Running a workflow still
        // needs one.
        crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID,
        crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID,
        crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID,
    ])
}

/// Secret-free tool Settings frozen for one Chat/Run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolBindingV1 {
    #[serde(
        default,
        skip_serializing_if = "super::tool_registry::ToolOptions::is_default"
    )]
    pub options: super::tool_registry::ToolOptions,
    pub capability_id: String,
    pub configuration: Value,
    /// Secret-free metadata for exact credential fields frozen with the Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_bindings: Vec<WorkflowToolCredentialBindingV1>,
    /// Exact model-facing definition discovered at freeze for dynamic tools
    /// (MCP). Absent for built-ins whose schemas are compile-time owned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<ModelToolDefinitionV1>,
}

/// One named credential field resolved from Settings without secret material.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolCredentialBindingV1 {
    pub name: String,
    pub credential_ref: StableId,
    pub field: String,
    pub field_names: BTreeSet<String>,
    pub revision: u64,
}

/// Durable per-invocation approval challenge a tool call is suspended on.
/// The decision id doubles as the broker invocation id, so one approval
/// command resolves exactly one tool call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolApprovalChallengeV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<super::approvals::FilesystemApprovalRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_scope: Option<String>,
    pub decision_id: String,
    pub invocation_id: String,
    pub nonce: String,
    pub expires_epoch_millis: u64,
    pub capability_id: String,
    pub call_id: String,
    /// Human-readable action title captured with the durable challenge.
    #[serde(default)]
    pub title: String,
    pub summary: String,
    /// Set when this suspension asks the user a question instead of requesting
    /// an authority decision. Question tools reuse the approval challenge so
    /// the suspension frame, resume nonce and owner isolation are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<question::QuestionChallengeV1>,
}

fn tool_approval_challenge(
    challenge: &ApprovalChallengeV1,
    call: &ModelToolCallV1,
) -> ToolApprovalChallengeV1 {
    let (title, summary) = tool_approval_copy(call);
    ToolApprovalChallengeV1 {
        filesystem: None,
        project_scope: None,
        question: None,
        decision_id: challenge.invocation_id.to_string(),
        invocation_id: challenge.invocation_id.to_string(),
        nonce: challenge.nonce.to_string(),
        expires_epoch_millis: challenge.expires_epoch_millis,
        capability_id: challenge.capability_id.to_string(),
        call_id: call.call_id.clone(),
        title,
        summary,
    }
}

/// Produces durable, secret-free approval copy from the exact model request.
/// The proposed arguments are safe to show because credentials are bound only
/// after authority approval and are never present in `ModelToolCallV1`.
fn tool_approval_copy(call: &ModelToolCallV1) -> (String, String) {
    let arguments = serde_json::to_string_pretty(&call.arguments)
        .unwrap_or_else(|_| "<arguments could not be formatted>".into());
    let (title, message) = match call.capability_id.as_str() {
        SHELL_CAPABILITY_ID => {
            let command = call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or(arguments.as_str());
            if contains_git_command(command) {
                (
                    "Allow Git shell command?".to_owned(),
                    format!(
                        "The model wants to run this host shell command containing Git operations:\n\n{command}"
                    ),
                )
            } else {
                (
                    "Allow host shell command?".to_owned(),
                    format!("The model wants to run this host shell command:\n\n{command}"),
                )
            }
        }
        PYTHON_CAPABILITY_ID | jobs::PYTHON_START => {
            let code = call
                .arguments
                .get("script")
                .or_else(|| call.arguments.get("code"))
                .and_then(Value::as_str)
                .unwrap_or(arguments.as_str());
            (
                "Allow host Python code?".to_owned(),
                format!("The model wants to run this Python code on the host:\n\n{code}"),
            )
        }
        id if id.starts_with(crate::runtime::comfyui::COMFYUI_CAPABILITY_PREFIX) => (
            "Allow ComfyUI workflow run?".to_owned(),
            format!(
                "The model wants to run the ComfyUI workflow tool '{}', which generates or edits images with these arguments:\n\n{arguments}",
                call.capability_id
            ),
        ),
        FILE_EDIT_CAPABILITY_ID => (
            "Allow file edit?".to_owned(),
            format!("The model wants to edit a file with these arguments:\n\n{arguments}"),
        ),
        FILE_WRITE_CAPABILITY_ID => (
            "Allow file write?".to_owned(),
            format!("The model wants to write a file with these arguments:\n\n{arguments}"),
        ),
        SUBAGENT_CAPABILITY_ID => (
            "Allow subagent task?".to_owned(),
            format!(
                "The model wants to delegate a task to a subagent ({}) with these arguments:\n\n{arguments}",
                call.capability_id
            ),
        ),
        _ => (
            format!("Allow {}?", call.name.replace('_', " ")),
            format!(
                "The model wants to run {} ({}) with these arguments:\n\n{arguments}",
                call.name, call.capability_id
            ),
        ),
    };
    (bounded_activity_text(title), bounded_activity_text(message))
}

fn contains_git_command(command: &str) -> bool {
    command
        .split(|character: char| {
            !(character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
        })
        .any(|token| token.eq_ignore_ascii_case("git") || token.eq_ignore_ascii_case("git.exe"))
}

/// Durable, UI-safe evidence for one authority-settled provider tool call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolActivityV1 {
    pub call_id: String,
    pub invocation_id: StableId,
    pub capability_id: String,
    pub path: String,
    pub status: String,
    pub summary: String,
    pub outcome_hash: String,
    pub replayed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredFileToolBindingV1 {
    /// Absent in legacy Chats, whose original path and approval contract stays frozen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_access_version: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "super::tool_registry::ToolOptions::is_default"
    )]
    pub options: super::tool_registry::ToolOptions,
    pub capability_id: String,
    pub provider_name: String,
    pub description: String,
    pub input_schema: Value,
    pub configuration: Value,
    pub configuration_hash: String,
    #[serde(deserialize_with = "deserialize_stored_file_tool_limit")]
    pub limit: StoredFileToolLimitV1,
    /// Secret-free lease metadata used only to materialize one invocation.
    /// Keep the durable field name stable for stored records.
    #[serde(
        default,
        rename = "opaqueBinding",
        alias = "secret",
        skip_serializing_if = "Option::is_none"
    )]
    pub secret: Option<StoredToolSecretBindingV1>,
    #[serde(default)]
    pub requires_approval: bool,
    /// StableId-safe internal identity for dynamic tools (MCP): a deterministic
    /// `mcp.<digest>` encoding. Built-ins keep this empty and encode their
    /// capability id directly throughout the broker/manifest chain.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub internal_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredToolSecretBindingV1 {
    pub name: String,
    pub credential_ref: StableId,
    pub field: String,
    pub field_names: BTreeSet<String>,
    pub revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StoredFileToolLimitV1 {
    ImageRead,
    LocalImageRead,
    Screenshot,
    Context {
        maximum_bytes: usize,
    },
    WorkspaceInstructions {
        configuration: aworkit_capability_host::workspace_instructions::Configuration,
    },
    Skill {
        configuration: aworkit_capability_host::skills::SkillConfiguration,
    },
    Read {
        maximum_bytes: usize,
    },
    Search {
        maximum_results: usize,
    },
    List {
        maximum_entries: usize,
    },
    Grep {
        maximum_matches: usize,
        maximum_files: usize,
    },
    Edit {
        maximum_bytes: usize,
    },
    Write {
        maximum_bytes: usize,
    },
    Shell {
        timeout_seconds: usize,
        maximum_output_bytes: usize,
    },
    Job {
        operation: String,
    },
    Python {
        timeout_seconds: usize,
        maximum_output_bytes: usize,
    },
    Todo,
    /// The Run's single durable completion objective. Unlike the task list it
    /// is a state machine (active/completed/cleared), so the frozen limit is
    /// the configuration-free variant exactly like `Todo`.
    Goal,
    /// Asks the user a question. Both question tools are answered by the user
    /// rather than executed, so the frozen limit carries no parameters.
    AskUser,
    /// Asks the user to choose a file or a folder through the OS dialog.
    Browse,
    /// One unattended one-shot delegation to a configured external agent. Every
    /// value was resolved from Settings at first input, so a later Settings
    /// change cannot alter a running Chat's delegation.
    ExternalAgent {
        /// Registry backend that runs the delegation, for example `codex`.
        backend: String,
        /// Absolute executable of the installed product.
        executable: String,
        /// Fixed adapter arguments from Settings.
        arguments: Vec<String>,
        /// Working directory fixed by the target, when it sets one. Absent
        /// falls back to the Chat's frozen workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<String>,
        /// Non-interactive policy fixed for every delegation from this target.
        permission_mode: String,
        /// Optional model fixed for every delegation from this target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Optional reasoning effort fixed for every delegation from this target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
    },
    WebSearch {
        configuration: WebSearchConfigurationV1,
    },
    /// One-way notification through the system Telegram bot. The recipient and
    /// the token are frozen from Settings; the model supplies only text.
    TelegramNotify {
        chat_id: String,
    },
    WebFetch {
        maximum_download_bytes: usize,
        maximum_extract_bytes: usize,
        #[serde(default, skip_serializing_if = "web::rendering_disabled")]
        render_when_needed: bool,
    },
    Subagent {
        /// Absent in old frozen Chats, whose read-only contract remains intact.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inherit_parent_tools: bool,
        /// Compatibility sink for bindings frozen before child turn caps were
        /// removed. New bindings omit this obsolete value.
        #[serde(default, rename = "maximum_turns", skip_serializing)]
        legacy_maximum_turns: Option<usize>,
        /// Structural admission bounds. Omitted at their defaults so legacy
        /// bindings re-encode byte-identically.
        #[serde(
            default = "subagent_default_maximum_depth",
            skip_serializing_if = "subagent_depth_is_default"
        )]
        maximum_depth: u32,
        #[serde(
            default = "subagent_default_maximum_children",
            skip_serializing_if = "subagent_children_is_default"
        )]
        maximum_children: u32,
        /// Whether a delegation runs as a background job by default. Absent in
        /// legacy bindings, which keep their original inline behavior.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
    /// Forked delegation: the child context begins from a declared, bounded
    /// projection of the delegating Agent's committed conversation.
    SubagentFork {
        maximum_items: usize,
        maximum_bytes: usize,
        #[serde(
            default = "subagent_default_maximum_depth",
            skip_serializing_if = "subagent_depth_is_default"
        )]
        maximum_depth: u32,
        #[serde(
            default = "subagent_default_maximum_children",
            skip_serializing_if = "subagent_children_is_default"
        )]
        maximum_children: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
    /// Owner-isolated listing, continuation or cancellation of a child scope.
    SubagentControl {
        operation: String,
        /// Whether resuming a settled child runs as a background job.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
    Mcp {
        server_id: String,
        tool_name: String,
        schema_hash: String,
    },
    /// One ComfyUI workflow tool. The endpoint, the workflow file and every
    /// parameter binding were resolved from Settings before the Run, so a
    /// later Settings change cannot alter what a running Chat executes.
    ComfyUi {
        /// ComfyUI base URL the frozen workflow is submitted to.
        endpoint: String,
        /// Absolute path of the frozen API workflow JSON.
        workflow_path: String,
        /// Frozen bindings: name, node id, input name, required and choices.
        parameters: Vec<Value>,
        /// Wait bound for one queued prompt, defaulting to 600 seconds for
        /// bindings frozen before the field existed.
        #[serde(default = "default_comfyui_timeout_seconds")]
        timeout_seconds: u32,
    },
    /// One read-only ComfyUI authoring helper. The endpoint was resolved from
    /// Settings before the Run, together with the workflow table the reader
    /// resolves ids in, so a later Settings edit cannot change what a running
    /// Chat inspects.
    ComfyUiAuthoring {
        /// ComfyUI base URL the helper reads.
        endpoint: String,
        /// Frozen `(workflow tool id -> workflow file path)` table.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        workflows: BTreeMap<String, String>,
        /// Frozen description of each configured workflow tool: id, display
        /// name, enable state, workflow path and parameter bindings. Absent in
        /// bindings frozen before the workbook became listable, so the reader
        /// falls back to the id and path table above.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tools: Vec<Value>,
    },
}

fn subagent_default_maximum_depth() -> u32 {
    SUBAGENT_DEFAULT_MAXIMUM_DEPTH
}

/// Default wait bound for a ComfyUI prompt frozen before timeoutSeconds existed.
fn default_comfyui_timeout_seconds() -> u32 {
    crate::runtime::comfyui::DEFAULT_COMFYUI_TIMEOUT_SECONDS
}

fn subagent_default_maximum_children() -> u32 {
    SUBAGENT_DEFAULT_MAXIMUM_CHILDREN
}

fn subagent_depth_is_default(value: &u32) -> bool {
    *value == SUBAGENT_DEFAULT_MAXIMUM_DEPTH
}

fn subagent_children_is_default(value: &u32) -> bool {
    *value == SUBAGENT_DEFAULT_MAXIMUM_CHILDREN
}

/// Decodes the current frozen tool limit while upgrading the only historical
/// web-search shape written by adapter v1. Keeping the migration at the
/// persisted-field boundary means all in-memory bindings use the canonical v2
/// configuration and can be compared or re-serialized without legacy state.
fn deserialize_stored_file_tool_limit<'de, D>(
    deserializer: D,
) -> Result<StoredFileToolLimitV1, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match serde_json::from_value::<StoredFileToolLimitV1>(value.clone()) {
        Ok(limit) => Ok(limit),
        Err(current_error) => {
            let Some(object) = value.as_object() else {
                return Err(serde::de::Error::custom(current_error));
            };
            let is_legacy_web_search = object.len() == 2
                && object.get("kind").and_then(Value::as_str) == Some("web_search")
                && object.contains_key("maximum_results");
            if !is_legacy_web_search {
                return Err(serde::de::Error::custom(current_error));
            }
            let maximum_results = object
                .get("maximum_results")
                .and_then(Value::as_u64)
                .filter(|value| (1..=WEB_SEARCH_MAXIMUM_RESULTS_V1).contains(value))
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    serde::de::Error::custom(
                        "legacy web-search maximum_results must be from 1 through 100",
                    )
                })?;
            let mut configuration = WebSearchConfigurationV1::default();
            configuration.maximum_results = maximum_results;
            Ok(StoredFileToolLimitV1::WebSearch { configuration })
        }
    }
}

impl StoredFileToolBindingV1 {
    pub(crate) fn is_callable(&self) -> bool {
        !matches!(
            self.limit,
            StoredFileToolLimitV1::WorkspaceInstructions { .. }
        )
    }
    pub(crate) fn definition(&self) -> ModelToolDefinitionV1 {
        ModelToolDefinitionV1 {
            capability_id: self.capability_id.clone(),
            name: self.provider_name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
        }
    }
}

/// Builds the complete attested built-in descriptor matrix for this desktop
/// generation. Approval classes live in the frozen manifest bindings; the
/// descriptor declares only capability semantics and side-effect classes.
/// Control capabilities implied by a bound host-process capability. Reading,
/// feeding, stopping or explicitly retaining a process the Chat was already
/// authorised to start is not new authority, so these are never a separate
/// enable decision that could leave a Chat on a second, legacy behaviour.
pub(crate) fn implied_job_control_ids(bound: &[String]) -> Vec<&'static str> {
    let launches_process = bound.iter().any(|id| {
        matches!(
            id.as_str(),
            "tool.shell.host" | "tool.shell.start" | "tool.python.host" | "tool.python.start"
        )
    });
    if !launches_process {
        return Vec::new();
    }
    vec![
        jobs::OUTPUT,
        jobs::INPUT,
        jobs::STOP,
        jobs::LIST,
        jobs::KEEP,
        jobs::RELEASE,
    ]
}

/// Offer the controls already frozen for any host shell or Python tool on this node.
pub(crate) fn extend_implied_job_controls(
    node_tools: &mut Vec<StoredFileToolBindingV1>,
    frozen_tools: &[StoredFileToolBindingV1],
) {
    let bound = node_tools
        .iter()
        .map(|tool| tool.capability_id.clone())
        .collect::<Vec<_>>();
    for implied in implied_job_control_ids(&bound) {
        if !bound.iter().any(|id| id == implied)
            && let Some(binding) = frozen_tools
                .iter()
                .find(|tool| tool.capability_id == implied)
        {
            node_tools.push(binding.clone());
        }
    }
}

pub(crate) fn file_tool_descriptors()
-> Result<BTreeMap<String, CapabilityDescriptor>, WorkflowPipelineError> {
    let mut descriptors = BTreeMap::new();
    for (capability_id, kind, scope, schema, side_effect, workspace) in [
        (
            jobs::START,
            CapabilityKind::Shell,
            "host.jobs",
            jobs::schema(jobs::START),
            SideEffectClass::NonIdempotent,
            true,
        ),
        (
            jobs::PYTHON_START,
            CapabilityKind::Python,
            "host.jobs",
            jobs::schema(jobs::PYTHON_START),
            SideEffectClass::NonIdempotent,
            true,
        ),
        (
            jobs::OUTPUT,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::OUTPUT),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            jobs::INPUT,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::INPUT),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            jobs::STOP,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::STOP),
            SideEffectClass::IdempotentWrite,
            false,
        ),
        (
            jobs::LIST,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::LIST),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            jobs::KEEP,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::KEEP),
            SideEffectClass::IdempotentWrite,
            false,
        ),
        (
            jobs::RELEASE,
            CapabilityKind::Plugin,
            "host.jobs",
            jobs::schema(jobs::RELEASE),
            SideEffectClass::IdempotentWrite,
            false,
        ),
        (
            image_tools::READ,
            CapabilityKind::FileRead,
            "image.read",
            image_tools::schema(image_tools::READ),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            image_tools::SCREENSHOT,
            CapabilityKind::Plugin,
            "screen.capture",
            image_tools::schema(image_tools::SCREENSHOT),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            "tool.context",
            CapabilityKind::Plugin,
            "context.read",
            result_compression::schema(),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            "tool.workspace_instructions",
            CapabilityKind::FileRead,
            "workspace_instructions.read",
            json!({"type":"object","properties":{},"additionalProperties":false}),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID,
            CapabilityKind::Plugin,
            crate::runtime::comfyui::COMFYUI_AUTHORING_SCOPE,
            crate::runtime::comfyui::comfyui_authoring_schema(
                crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID,
            ),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID,
            CapabilityKind::Plugin,
            crate::runtime::comfyui::COMFYUI_AUTHORING_SCOPE,
            crate::runtime::comfyui::comfyui_authoring_schema(
                crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID,
            ),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID,
            CapabilityKind::Plugin,
            crate::runtime::comfyui::COMFYUI_AUTHORING_SCOPE,
            crate::runtime::comfyui::comfyui_authoring_schema(
                crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID,
            ),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            SKILL_CAPABILITY_ID,
            CapabilityKind::FileRead,
            "skills.read",
            skills::schema(),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            FILE_READ_CAPABILITY_ID,
            CapabilityKind::FileRead,
            FILE_READ_SCOPE,
            file_read_schema(),
            SideEffectClass::ReadOnly,
            true,
        ),
        (
            FILE_SEARCH_CAPABILITY_ID,
            CapabilityKind::FileSearch,
            FILE_SEARCH_SCOPE,
            file_search_schema(),
            SideEffectClass::ReadOnly,
            true,
        ),
        (
            FILE_LIST_CAPABILITY_ID,
            CapabilityKind::FileList,
            FILE_LIST_SCOPE,
            file_list_schema(),
            SideEffectClass::ReadOnly,
            true,
        ),
        (
            FILE_GREP_CAPABILITY_ID,
            CapabilityKind::FileGrep,
            FILE_GREP_SCOPE,
            file_grep_schema(),
            SideEffectClass::ReadOnly,
            true,
        ),
        (
            FILE_EDIT_CAPABILITY_ID,
            CapabilityKind::FileEdit,
            FILE_EDIT_SCOPE,
            file_edit_schema(),
            SideEffectClass::IdempotentWrite,
            true,
        ),
        (
            FILE_WRITE_CAPABILITY_ID,
            CapabilityKind::FileWrite,
            FILE_WRITE_SCOPE,
            file_write_schema(),
            SideEffectClass::IdempotentWrite,
            true,
        ),
        (
            SHELL_CAPABILITY_ID,
            CapabilityKind::Shell,
            SHELL_SCOPE,
            shell_schema(),
            SideEffectClass::NonIdempotent,
            true,
        ),
        (
            PYTHON_CAPABILITY_ID,
            CapabilityKind::Python,
            PYTHON_SCOPE,
            python_schema(),
            SideEffectClass::NonIdempotent,
            true,
        ),
        (
            TODO_CAPABILITY_ID,
            CapabilityKind::Todo,
            TODO_SCOPE,
            todo_schema(),
            SideEffectClass::Pure,
            false,
        ),
        (
            GOAL_CAPABILITY_ID,
            CapabilityKind::Goal,
            GOAL_SCOPE,
            goal_schema(),
            SideEffectClass::Pure,
            false,
        ),
        (
            ASK_USER_CAPABILITY_ID,
            CapabilityKind::AskUser,
            ASK_USER_SCOPE,
            question_schema(ASK_USER_CAPABILITY_ID),
            SideEffectClass::Pure,
            false,
        ),
        (
            BROWSE_CAPABILITY_ID,
            CapabilityKind::Browse,
            BROWSE_SCOPE,
            question_schema(BROWSE_CAPABILITY_ID),
            SideEffectClass::Pure,
            false,
        ),
        (
            WEB_SEARCH_CAPABILITY_ID,
            CapabilityKind::WebSearch,
            WEB_SEARCH_SCOPE,
            web_search_schema(),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            WEB_FETCH_CAPABILITY_ID,
            CapabilityKind::WebFetch,
            WEB_FETCH_SCOPE,
            web_fetch_schema(),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            WEB_EXTRACT_CAPABILITY_ID,
            CapabilityKind::WebFetch,
            WEB_EXTRACT_SCOPE,
            web_extract_schema(),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            TELEGRAM_NOTIFY_CAPABILITY_ID,
            CapabilityKind::Notify,
            TELEGRAM_NOTIFY_SCOPE,
            native_tool_schema(TELEGRAM_NOTIFY_CAPABILITY_ID),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_SCOPE,
            subagent_schema(),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_CODEX_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_EXTERNAL_SCOPE,
            native_tool_schema(SUBAGENT_CODEX_CAPABILITY_ID),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_CLAUDE_CODE_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_EXTERNAL_SCOPE,
            native_tool_schema(SUBAGENT_CLAUDE_CODE_CAPABILITY_ID),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_FORK_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_SCOPE,
            native_tool_schema(SUBAGENT_FORK_CAPABILITY_ID),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_LIST_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_SCOPE,
            native_tool_schema(SUBAGENT_LIST_CAPABILITY_ID),
            SideEffectClass::ReadOnly,
            false,
        ),
        (
            SUBAGENT_MESSAGE_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_SCOPE,
            native_tool_schema(SUBAGENT_MESSAGE_CAPABILITY_ID),
            SideEffectClass::NonIdempotent,
            false,
        ),
        (
            SUBAGENT_CANCEL_CAPABILITY_ID,
            CapabilityKind::Subagent,
            SUBAGENT_SCOPE,
            native_tool_schema(SUBAGENT_CANCEL_CAPABILITY_ID),
            SideEffectClass::IdempotentWrite,
            false,
        ),
    ] {
        let mut descriptor = CapabilityDescriptor::build(
            capability_id,
            builtin_tool_adapter_version(capability_id),
            kind,
            side_effect,
        )
        .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
        descriptor.guarantees_same_id_deduplication = false;
        descriptor.supports_cancellation = true;
        descriptor.allowed_scopes = vec![scope.to_owned()];
        if capability_id == WEB_SEARCH_CAPABILITY_ID {
            // Credentialed providers redeem one invocation-scoped API key.
            // Keyless routes use the same descriptor with no lease handle.
            descriptor.secret_slots = vec![WEB_SEARCH_API_KEY_SECRET_SLOT.to_owned()];
        }
        if capability_id == TELEGRAM_NOTIFY_CAPABILITY_ID {
            // The frozen bot token is redeemed for exactly one send.
            descriptor.secret_slots = vec![TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned()];
        }
        descriptor.requires_workspace = workspace;
        descriptor.maximum_concurrency = if capability_id == image_tools::SCREENSHOT {
            1
        } else {
            8
        };
        descriptor.max_input_bytes = MAXIMUM_TOOL_PAYLOAD_BYTES;
        descriptor.max_output_bytes = MAXIMUM_TOOL_RESULT_BYTES;
        descriptor.input_schema_hash = Some(canonical_hash(&file_access::descriptor_schema(
            capability_id,
            schema,
        ))?);
        descriptor
            .rehash()
            .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
        descriptors.insert(capability_id.to_owned(), descriptor);
    }
    Ok(descriptors)
}

/// Todo v1.1 adds the provider-standard in-progress state without changing
/// the authority or side-effect class of any other built-in capability.
fn builtin_tool_adapter_version(capability_id: &str) -> &'static str {
    if capability_id == TODO_CAPABILITY_ID {
        TODO_TOOL_ADAPTER_VERSION
    } else if capability_id == WEB_SEARCH_CAPABILITY_ID {
        WEB_SEARCH_TOOL_ADAPTER_VERSION
    } else {
        FILE_TOOL_ADAPTER_VERSION
    }
}

/// Builds a per-tool dynamic descriptor for one `mcp://<server>/<tool>`
/// capability. MCP tools are server-defined, so their descriptors exist for
/// authority-binding identity only and are never registered in the frozen
/// capability-host registry; dispatch executes through the session manager.
/// The descriptor identity uses the StableId-safe `mcp.<digest>` internal id
/// because `mcp://…` ids violate the capability-host name grammar.
pub(crate) fn mcp_tool_descriptor(
    internal_id: &str,
) -> Result<CapabilityDescriptor, WorkflowPipelineError> {
    let mut descriptor = CapabilityDescriptor::build(
        internal_id,
        MCP_ADAPTER_VERSION,
        CapabilityKind::Mcp,
        SideEffectClass::Unknown,
    )
    .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
    descriptor.guarantees_same_id_deduplication = false;
    descriptor.supports_cancellation = true;
    descriptor.allowed_scopes = vec![MCP_SCOPE.to_owned()];
    descriptor.requires_workspace = false;
    descriptor.maximum_concurrency = 4;
    descriptor.max_input_bytes = MAXIMUM_TOOL_PAYLOAD_BYTES;
    descriptor.max_output_bytes = MAXIMUM_TOOL_RESULT_BYTES;
    descriptor
        .rehash()
        .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
    Ok(descriptor)
}

/// Builds the per-tool descriptor for one ComfyUI workflow tool.
///
/// A workflow tool's schema is derived from Settings, so its descriptor is
/// generated rather than compiled into the frozen built-in matrix. Like an MCP
/// function it exists for authority-binding identity only: freeze records its
/// version and hash in the manifest, and dispatch re-derives and re-checks them
/// before executing in process. It is therefore never registered in the
/// capability-host registry.
pub(crate) fn comfyui_tool_descriptor(
    capability_id: &str,
) -> Result<CapabilityDescriptor, WorkflowPipelineError> {
    let mut descriptor = CapabilityDescriptor::build(
        capability_id,
        crate::runtime::comfyui::COMFYUI_ADAPTER_VERSION,
        CapabilityKind::Plugin,
        SideEffectClass::NonIdempotent,
    )
    .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
    descriptor.guarantees_same_id_deduplication = false;
    descriptor.supports_cancellation = true;
    descriptor.allowed_scopes = vec![crate::runtime::comfyui::COMFYUI_RUN_SCOPE.to_owned()];
    descriptor.requires_workspace = false;
    descriptor.maximum_concurrency = 4;
    descriptor.max_input_bytes = MAXIMUM_TOOL_PAYLOAD_BYTES;
    descriptor.max_output_bytes = MAXIMUM_TOOL_RESULT_BYTES;
    descriptor
        .rehash()
        .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
    Ok(descriptor)
}

/// One resolved external-agent delegation target, frozen with the Chat.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ResolvedExternalAgentTargetV1 {
    /// Registry backend that runs the delegation, for example `codex`.
    pub backend: String,
    /// Absolute executable of the installed product.
    pub executable: String,
    /// Fixed adapter arguments.
    pub arguments: Vec<String>,
    /// Working directory fixed by the target, when it sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    /// Non-interactive policy fixed for every delegation from this target.
    pub permission_mode: String,
    /// Optional model fixed for every delegation from this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort fixed for every delegation from this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Freezes one external-agent delegation tool from the target resolved at first
/// input. An unresolved or mismatched target fails closed: the delegation never
/// reaches a product process with guessed configuration.
fn freeze_external_agent(
    requested: &WorkflowToolBindingV1,
) -> Result<(String, String, Value, StoredFileToolLimitV1), WorkflowPipelineError> {
    let object = requested
        .configuration
        .as_object()
        .ok_or_else(|| invalid_tool("external delegation configuration must be an object"))?;
    if object.len() != 4
        || object.get("authorityMode") != Some(&json!("run_subagent"))
        || object.get("requiresApproval") != Some(&json!(true))
        || !object.get("targetId").is_some_and(Value::is_string)
    {
        return Err(invalid_tool(
            "external delegation configuration does not match the installed adapter contract",
        ));
    }
    let resolved: ResolvedExternalAgentTargetV1 =
        serde_json::from_value(object.get("resolvedTarget").cloned().ok_or_else(|| {
            invalid_tool("external delegation target was not resolved at freeze")
        })?)
        .map_err(|_| invalid_tool("external delegation target is malformed"))?;
    let (provider_name, backend) = match requested.capability_id.as_str() {
        SUBAGENT_CODEX_CAPABILITY_ID => (SUBAGENT_CODEX_PROVIDER_NAME, "codex"),
        SUBAGENT_CLAUDE_CODE_CAPABILITY_ID => (SUBAGENT_CLAUDE_CODE_PROVIDER_NAME, "claude-code"),
        _ => return Err(invalid_tool("external delegation tool is not installed")),
    };
    if resolved.backend != backend {
        return Err(invalid_tool(
            "external delegation target does not match the selected tool's product",
        ));
    }
    Ok((
        provider_name.to_owned(),
        format!(
            "Delegate one self-contained task to the configured {backend} external agent and return its final answer. The child cannot see this Chat, runs unattended under the permission mode fixed in Settings, and only its final answer returns."
        ),
        native_tool_schema(&requested.capability_id),
        StoredFileToolLimitV1::ExternalAgent {
            backend: resolved.backend,
            executable: resolved.executable,
            arguments: resolved.arguments,
            working_directory: resolved.working_directory,
            permission_mode: resolved.permission_mode,
            model: resolved.model,
            reasoning_effort: resolved.reasoning_effort,
        },
    ))
}

/// Validates and freezes the exact authority-relevant subset of tool Settings
/// for every built-in tool in the v1 matrix. Approval classes come from the
/// tool id, not from model output.
pub(crate) fn freeze_file_tool_bindings(
    requested: &[WorkflowToolBindingV1],
) -> Result<Vec<StoredFileToolBindingV1>, WorkflowPipelineError> {
    let mut seen = BTreeSet::new();
    let mut bindings = Vec::with_capacity(requested.len());
    for requested in requested {
        if !seen.insert(requested.capability_id.as_str()) {
            return Err(invalid_tool("duplicate tool binding"));
        }
        let native = super::tool_registry::native_tool(&requested.capability_id);
        requested
            .options
            .validate(native.map_or("mcp", |tool| tool.execution.as_str()))
            .map_err(|error| invalid_tool(&error))?;
        let (provider_name, description, input_schema, limit) = match native.map_or(requested.capability_id.as_str(), |tool| tool.executor.as_str()) {
            "image.read" | "screenshot" => image_tools::freeze(&requested.capability_id, &requested.configuration)?,
            "context" => (
                "context".into(),
                "Read or search original compressed tool output by its reference, or inspect compression statistics. Use originals for exact counts, quotes and edits. Read offsets are UTF-8 bytes; search offsets are ranked matches.".into(),
                result_compression::schema(),
                StoredFileToolLimitV1::Context { maximum_bytes: exact_unsigned_configuration(&requested.configuration, &[("authorityMode",json!("context_read"))], "maximumBytes", 256, 65536)? },
            ),
            "workspace_instructions" => (
                String::new(), "Automatic workspace instructions".into(), Value::Null,
                StoredFileToolLimitV1::WorkspaceInstructions {
                    configuration: workspace_instructions::configuration(&requested.configuration).map_err(|e| invalid_tool(&e))?,
                },
            ),
            "skill" => (
                "skill".to_owned(),
                aworkit_capability_host::skills::TOOL_DESCRIPTION.to_owned(),
                skills::schema(),
                StoredFileToolLimitV1::Skill { configuration: skills::configuration(&requested.configuration).map_err(|e| invalid_tool(&e))? },
            ),
            "files.read" => (
                FILE_READ_PROVIDER_NAME.to_owned(),
                "Read a UTF-8 file by absolute or workspace-relative path. External paths use the approval policy.".to_owned(),
                file_read_schema(),
                StoredFileToolLimitV1::Read {
                    maximum_bytes: exact_unsigned_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("read".into())),
                        ],
                        "maximumBytes",
                        1,
                        PROJECT_FILE_READ_MAXIMUM_BYTES_V1,
                    )?,
                },
            ),
            "files.search" => (
                FILE_SEARCH_PROVIDER_NAME.to_owned(),
                "Find exact text in a file by absolute or workspace-relative path.".to_owned(),
                file_search_schema(),
                StoredFileToolLimitV1::Search {
                    maximum_results: exact_unsigned_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("search".into())),
                        ],
                        "maximumResults",
                        1,
                        PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1,
                    )?,
                },
            ),
            "files.list" => (
                FILE_LIST_PROVIDER_NAME.to_owned(),
                "List files matching a glob beneath an absolute or workspace-relative directory, newest first.".to_owned(),
                file_list_schema(),
                StoredFileToolLimitV1::List {
                    maximum_entries: exact_unsigned_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("list".into())),
                        ],
                        "maximumEntries",
                        1,
                        PROJECT_FILE_LIST_MAXIMUM_ENTRIES_V1,
                    )?,
                },
            ),
            "files.grep" => (
                FILE_GREP_PROVIDER_NAME.to_owned(),
                "Regex-search text files beneath an absolute or workspace-relative directory, or inside one named file, with line context. The project's own ignore declarations (.gitignore, .ignore, .rgignore, at any depth), generated dependency and build trees, hidden entries and binary files are skipped unless one is named directly as the path. The scan is bounded by matches, files and time and the result states explicitly when a bound stopped it, so an incomplete search is never read as an absent pattern.".to_owned(),
                file_grep_schema(),
                StoredFileToolLimitV1::Grep {
                    maximum_matches: exact_unsigned_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("grep".into())),
                        ],
                        "maximumMatches",
                        1,
                        PROJECT_FILE_GREP_MAXIMUM_MATCHES_V1,
                    )?,
                    maximum_files: PROJECT_FILE_GREP_MAXIMUM_FILES_V1 as usize,
                },
            ),
            "files.edit" => (
                FILE_EDIT_PROVIDER_NAME.to_owned(),
                "Replace one exact text range in a file atomically. External paths use the approval policy.".to_owned(),
                file_edit_schema(),
                StoredFileToolLimitV1::Edit {
                    maximum_bytes: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("write".into())),
                            ("requiresApproval", Value::Bool(true)),
                        ],
                        &[("maximumBytes", 1, PROJECT_FILE_WRITE_MAXIMUM_BYTES_V1)],
                    )?
                    .get("maximumBytes")
                    .expect("frozen maximumBytes"),
                },
            ),
            "files.write" => (
                FILE_WRITE_PROVIDER_NAME.to_owned(),
                "Create or replace a file with exact content. External paths use the approval policy.".to_owned(),
                file_write_schema(),
                StoredFileToolLimitV1::Write {
                    maximum_bytes: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("project_files".into())),
                            ("effect", Value::String("write".into())),
                            ("requiresApproval", Value::Bool(true)),
                        ],
                        &[("maximumBytes", 1, PROJECT_FILE_WRITE_MAXIMUM_BYTES_V1)],
                    )?
                    .get("maximumBytes")
                    .expect("frozen maximumBytes"),
                },
            ),
            "shell.start" | "python.start" | "job.output" | "job.input" | "job.stop" | "job.list" | "job.keep" | "job.release" => jobs::freeze(&requested.capability_id, &requested.configuration)?,
            "shell.host" => (
                SHELL_PROVIDER_NAME.to_owned(),
                "Run a host shell command. With job controls enabled, long commands yield a job ID and continue running. The working directory is not a sandbox. Approval follows the selected mode.".to_owned(),
                shell_schema(),
                StoredFileToolLimitV1::Shell {
                    timeout_seconds: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("host_shell".into())),
                            ("requiresApproval", Value::Bool(true)),
                        ],
                        &[
                            ("timeoutSeconds", 1, 300),
                            ("maximumOutputBytes", 1, 262_144),
                        ],
                    )?
                    .get("timeoutSeconds")
                    .expect("frozen timeoutSeconds"),
                    maximum_output_bytes: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("host_shell".into())),
                            ("requiresApproval", Value::Bool(true)),
                        ],
                        &[
                            ("timeoutSeconds", 1, 300),
                            ("maximumOutputBytes", 1, 262_144),
                        ],
                    )?
                    .get("maximumOutputBytes")
                    .expect("frozen maximumOutputBytes"),
                },
            ),
            "python.host" => (
                PYTHON_PROVIDER_NAME.to_owned(),
                "Run an isolated-interpreter Python script on the host. With job controls bound, return a job ID after a soft wait; otherwise use bounded legacy execution.".to_owned(),
                python_schema(),
                StoredFileToolLimitV1::Python {
                    timeout_seconds: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("host_python".into())),
                            ("requiresApproval", Value::Bool(true)),
                            ("isolatedInterpreter", Value::Bool(true)),
                        ],
                        &[
                            ("timeoutSeconds", 1, 300),
                            ("maximumOutputBytes", 1, 262_144),
                        ],
                    )?
                    .get("timeoutSeconds")
                    .expect("frozen timeoutSeconds"),
                    maximum_output_bytes: *freeze_configuration(
                        &requested.configuration,
                        &[
                            ("authorityMode", Value::String("host_python".into())),
                            ("requiresApproval", Value::Bool(true)),
                            ("isolatedInterpreter", Value::Bool(true)),
                        ],
                        &[
                            ("timeoutSeconds", 1, 300),
                            ("maximumOutputBytes", 1, 262_144),
                        ],
                    )?
                    .get("maximumOutputBytes")
                    .expect("frozen maximumOutputBytes"),
                },
            ),
            "todo" => {
                freeze_configuration(
                    &requested.configuration,
                    &[("authorityMode", Value::String("run_todo".into()))],
                    &[],
                )?;
                (
                    TODO_PROVIDER_NAME.to_owned(),
                    "Replace the Run's task list with an ordered checklist of pending, in-progress, or completed items.".to_owned(),
                    todo_schema(),
                    StoredFileToolLimitV1::Todo,
                )
            }
            "goal" => {
                freeze_configuration(
                    &requested.configuration,
                    &[("authorityMode", Value::String("run_goal".into()))],
                    &[],
                )?;
                (
                    GOAL_PROVIDER_NAME.to_owned(),
                    "Read or change the Run's single durable goal: the one outcome the Chat is working toward. Set it when the user states a durable objective, read it after a pause or compaction, update it when the objective changes, complete it only when the outcome is verified, and clear it when the user abandons it.".to_owned(),
                    goal_schema(),
                    StoredFileToolLimitV1::Goal,
                )
            }
            "ask_user" => {
                freeze_configuration(
                    &requested.configuration,
                    &[("authorityMode", Value::String("run_question".into()))],
                    &[],
                )?;
                (
                    ASK_USER_PROVIDER_NAME.to_owned(),
                    "Ask the user a question and wait for their answer. Use it when only the user can decide, offer short labelled options instead of guessing, and do not ask again once they answer.".to_owned(),
                    question_schema(ASK_USER_CAPABILITY_ID),
                    StoredFileToolLimitV1::AskUser,
                )
            }
            "browse" => {
                freeze_configuration(
                    &requested.configuration,
                    &[("authorityMode", Value::String("run_browse".into()))],
                    &[],
                )?;
                (
                    BROWSE_PROVIDER_NAME.to_owned(),
                    "Ask the user to choose a file or a folder through the operating system dialog. State what you need it for; the user chooses the path, and a dismissed dialog returns cancelled: true.".to_owned(),
                    question_schema(BROWSE_CAPABILITY_ID),
                    StoredFileToolLimitV1::Browse,
                )
            }
            "web_search" => (
                WEB_SEARCH_PROVIDER_NAME.to_owned(),
                "Search the web with frozen provider routing, retry, cache, and keyless-rescue settings; return a requested number of bounded title/snippet/url results.".to_owned(),
                web_search_schema(),
                StoredFileToolLimitV1::WebSearch {
                    configuration: freeze_web_search_configuration(requested)?,
                },
            ),
            "web_fetch" => (
                WEB_FETCH_PROVIDER_NAME.to_owned(),
                "Fetch one HTTPS page as structured text; render JavaScript only when needed. Partial results include documentId and nextOffset; read more using those fields and the same URL without re-fetching.".to_owned(),
                web_fetch_schema(),
                web::freeze_web_configuration(&requested.configuration)?,
            ),
            "web_extract" => (
                WEB_EXTRACT_PROVIDER_NAME.to_owned(),
                "Fetch and extract up to ten HTTPS pages independently, rendering JavaScript when needed. To read more, pass documentId, offset=nextOffset, and exactly the same single URL. Use this after web search before making current price, availability, news, score, or other live-data claims.".to_owned(),
                web_extract_schema(),
                web::freeze_web_configuration(&requested.configuration)?,
            ),
            "telegram.notify" => (
                TELEGRAM_NOTIFY_PROVIDER_NAME.to_owned(),
                "Send a one-way Telegram message to the notification chat paired in Settings. The recipient is fixed by Settings, so the call supplies only the text and its severity.".to_owned(),
                native_tool_schema(TELEGRAM_NOTIFY_CAPABILITY_ID),
                StoredFileToolLimitV1::TelegramNotify {
                    chat_id: freeze_telegram_notify_chat_id(&requested.configuration)?,
                },
            ),
            "subagent_codex" | "subagent_claude_code" => freeze_external_agent(requested)?,
            "subagent" => subagent::freeze(requested)?,
            "subagent_fork" => subagent::freeze_fork(requested)?,
            "subagent_list" | "subagent_message" | "subagent_cancel" => {
                subagent::freeze_control(&requested.capability_id, requested)?
            }
            crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID
            | crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID
            | crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID => {
                freeze_comfyui_authoring(requested)?
            }
            id if crate::runtime::comfyui::is_comfyui_workflow_capability(id) => {
                freeze_comfyui_binding(requested)?
            }
            id if id.starts_with(MCP_CAPABILITY_PREFIX) => freeze_mcp_binding(requested)?,
            _ => return Err(invalid_tool("tool binding has no installed native adapter")),
        };
        let internal_id = if requested.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
            mcp_internal_id(&requested.capability_id)
        } else {
            String::new()
        };
        let provider_name = native.map_or(provider_name, |tool| tool.provider_name.clone());
        let secret = freeze_tool_secret(requested, &limit)?;
        let description = if requested.options.instructions.is_some() {
            super::tool_registry::native_tool(&requested.capability_id)
                .map_or(description, |tool| tool.description.clone())
        } else {
            description
        };
        let mut options = requested.options.clone();
        if options.instructions.is_some() && options.executable.is_none() {
            options.executable = match requested.capability_id.as_str() {
                SHELL_CAPABILITY_ID | jobs::START => Some(
                    shell_program()
                        .map_err(|error| invalid_tool(&error))?
                        .to_string_lossy()
                        .into_owned(),
                ),
                PYTHON_CAPABILITY_ID | jobs::PYTHON_START => Some(
                    python_program()
                        .map_err(|error| invalid_tool(&error))?
                        .to_string_lossy()
                        .into_owned(),
                ),
                _ => None,
            };
        }
        if let Some(executable) = &options.executable {
            options.executable = Some(
                stable_executable(PathBuf::from(executable), "tool executable")
                    .map_err(|error| invalid_tool(&error))?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        bindings.push(StoredFileToolBindingV1 {
            file_access_version: file_access::is_file_tool(&requested.capability_id).then_some(1),
            options,
            capability_id: requested.capability_id.clone(),
            provider_name,
            description,
            input_schema,
            configuration_hash: canonical_hash(&requested.configuration)?,
            configuration: requested.configuration.clone(),
            limit,
            secret,
            requires_approval: if requested.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
                mcp_approval::requires_approval(requested)?
            } else {
                file_access::is_file_tool(&requested.capability_id)
                    || requested.options.approval_mode.is_some()
                    || !approval_free_tool_ids().contains(requested.capability_id.as_str())
            },
            internal_id,
        });
    }
    Ok(bindings)
}

/// Freezes one read-only ComfyUI authoring helper.
///
/// The frozen configuration carries the endpoint the helper reads and, for the
/// workflow reader, the exact workflow table resolved from Settings. The
/// model-facing definition travels in the binding exactly like an MCP function,
/// so the generated schema cannot drift from what the model is told.
fn freeze_comfyui_authoring(
    requested: &WorkflowToolBindingV1,
) -> Result<(String, String, Value, StoredFileToolLimitV1), WorkflowPipelineError> {
    let capability_id = requested.capability_id.as_str();
    let provider_name = crate::runtime::comfyui::comfyui_authoring_provider_name(capability_id)
        .ok_or_else(|| invalid_tool("unknown ComfyUI authoring capability"))?
        .to_owned();
    let object = requested
        .configuration
        .as_object()
        .ok_or_else(|| invalid_tool("ComfyUI authoring configuration must be an object"))?;
    let mut allowed = BTreeSet::from(["endpoint"]);
    if capability_id == crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID {
        allowed.insert("workflows");
        allowed.insert("tools");
    }
    if object.keys().map(String::as_str).collect::<BTreeSet<_>>() != allowed {
        return Err(invalid_tool(
            "ComfyUI authoring configuration accepts endpoint and, for the workflow reader, workflows and tools",
        ));
    }
    let endpoint = object
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_tool("ComfyUI authoring endpoint is missing"))?
        .to_owned();
    let mut workflows = BTreeMap::new();
    if let Some(table) = object.get("workflows") {
        let table = table
            .as_object()
            .ok_or_else(|| invalid_tool("ComfyUI workflow table must be an object"))?;
        if table.len() > 256 {
            return Err(invalid_tool("ComfyUI workflow table is too large"));
        }
        for (id, path) in table {
            let path = path
                .as_str()
                .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
                .ok_or_else(|| invalid_tool("ComfyUI workflow path is missing"))?;
            workflows.insert(id.clone(), path.to_owned());
        }
    }
    let tools = match object.get("tools") {
        Some(tools) => {
            let tools = tools
                .as_array()
                .ok_or_else(|| invalid_tool("ComfyUI workflow tool list must be an array"))?;
            if tools.len() > 256 || tools.iter().any(|tool| !tool.is_object()) {
                return Err(invalid_tool("ComfyUI workflow tool list is unusable"));
            }
            tools.clone()
        }
        None => Vec::new(),
    };
    let definition = requested
        .definition
        .clone()
        .ok_or_else(|| invalid_tool("ComfyUI authoring binding needs its generated definition"))?;
    if definition.capability_id != requested.capability_id {
        return Err(invalid_tool(
            "ComfyUI authoring definition capability id does not match the binding",
        ));
    }
    Ok((
        provider_name,
        crate::runtime::comfyui::comfyui_authoring_description(capability_id)
            .unwrap_or_default()
            .to_owned(),
        crate::runtime::comfyui::comfyui_authoring_schema(capability_id),
        StoredFileToolLimitV1::ComfyUiAuthoring {
            endpoint,
            workflows,
            tools,
        },
    ))
}

/// Freezes one `mcp://<server>/<tool>` binding. The configuration carries
/// exactly the two resolution keys; the model-facing name, description, and
/// schema come from the definition discovered at freeze (or a generated
/// permissive fallback for callers without discovery). The session layer
/// enforces the exact discovered schema hash on every call.
/// Freezes one ComfyUI workflow tool.
///
/// The frozen configuration carries the endpoint, the workflow file and every
/// `(node id, input name)` binding. The model-facing definition travels in the
/// binding exactly like an MCP function, so the generated schema cannot drift
/// from what the model is told.
fn freeze_comfyui_binding(
    requested: &WorkflowToolBindingV1,
) -> Result<(String, String, Value, StoredFileToolLimitV1), WorkflowPipelineError> {
    let object = requested
        .configuration
        .as_object()
        .ok_or_else(|| invalid_tool("ComfyUI tool configuration must be an object"))?;
    let observed = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
    if observed != BTreeSet::from(["endpoint", "workflowPath", "parameters"])
        && observed != BTreeSet::from(["endpoint", "workflowPath", "parameters", "timeoutSeconds"])
    {
        return Err(invalid_tool(
            "ComfyUI tool configuration accepts endpoint, workflowPath, parameters and optional timeoutSeconds",
        ));
    }
    let endpoint = object
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_tool("ComfyUI tool endpoint is missing"))?
        .to_owned();
    let workflow_path = object
        .get("workflowPath")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_tool("ComfyUI tool workflow path is missing"))?
        .to_owned();
    let parameters = object
        .get("parameters")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_tool("ComfyUI tool parameters must be an array"))?
        .clone();
    if parameters.len() > 128 {
        return Err(invalid_tool("ComfyUI tool has too many parameters"));
    }
    let timeout_seconds = match object.get("timeoutSeconds") {
        None => crate::runtime::comfyui::DEFAULT_COMFYUI_TIMEOUT_SECONDS,
        Some(value) => {
            let timeout = value
                .as_u64()
                .and_then(|timeout| u32::try_from(timeout).ok())
                .filter(|timeout| {
                    (crate::runtime::comfyui::MINIMUM_COMFYUI_TIMEOUT_SECONDS
                        ..=crate::runtime::comfyui::MAXIMUM_COMFYUI_TIMEOUT_SECONDS)
                        .contains(timeout)
                })
                .ok_or_else(|| {
                    invalid_tool("ComfyUI timeoutSeconds must be an integer from 30 through 3600")
                })?;
            timeout
        }
    };
    let definition = requested
        .definition
        .clone()
        .ok_or_else(|| invalid_tool("ComfyUI tool binding needs its generated definition"))?;
    if definition.capability_id != requested.capability_id {
        return Err(invalid_tool(
            "ComfyUI tool definition capability id does not match the binding",
        ));
    }
    Ok((
        definition.name.clone(),
        definition.description.clone(),
        definition.input_schema.clone(),
        StoredFileToolLimitV1::ComfyUi {
            endpoint,
            workflow_path,
            parameters,
            timeout_seconds,
        },
    ))
}

fn freeze_mcp_binding(
    requested: &WorkflowToolBindingV1,
) -> Result<(String, String, Value, StoredFileToolLimitV1), WorkflowPipelineError> {
    let (server_id, tool) =
        split_mcp_capability(&requested.capability_id).map_err(|error| invalid_tool(&error))?;
    let object = requested
        .configuration
        .as_object()
        .ok_or_else(|| invalid_tool("tool configuration must be an object"))?;
    let observed = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
    if observed != BTreeSet::from(["serverId", "tool"])
        && observed != BTreeSet::from(["serverId", "tool", "annotations"])
    {
        return Err(invalid_tool(
            "MCP tool configuration accepts serverId, tool, and optional annotations",
        ));
    }
    let configured_server = object
        .get("serverId")
        .and_then(Value::as_str)
        .filter(|value| StableId::parse((*value).to_owned()).is_ok())
        .ok_or_else(|| invalid_tool("MCP serverId is not a valid stable identifier"))?;
    let configured_tool = object
        .get("tool")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256 && !value.contains('\0'))
        .ok_or_else(|| invalid_tool("MCP tool name is empty, oversized, or malformed"))?;
    if configured_server != server_id || configured_tool != tool {
        return Err(invalid_tool(
            "MCP capability id does not match the serverId/tool configuration",
        ));
    }
    let definition = requested
        .definition
        .clone()
        .unwrap_or_else(|| ModelToolDefinitionV1 {
            capability_id: requested.capability_id.clone(),
            name: mcp_provider_name(server_id, &mcp_fallback_label(server_id), tool),
            description: format!("Call MCP tool '{tool}' on server '{server_id}'."),
            input_schema: json!({"type": "object", "additionalProperties": true}),
        });
    if definition.capability_id != requested.capability_id {
        return Err(invalid_tool(
            "MCP tool definition capability id does not match the binding",
        ));
    }
    let schema_hash = mcp_schema_hash(&definition.input_schema);
    Ok((
        portable_frozen_name(server_id, tool, &definition.name),
        definition.description.clone(),
        definition.input_schema.clone(),
        StoredFileToolLimitV1::Mcp {
            server_id: server_id.to_owned(),
            tool_name: tool.to_owned(),
            schema_hash,
        },
    ))
}

/// Deterministic StableId-safe internal identity for one MCP capability. The
/// model-facing `mcp://<server>/<tool>` id stays in the binding while every
/// broker/manifest/descriptor layer uses this digest form.
pub(crate) fn mcp_internal_id(capability_id: &str) -> String {
    let digest = super::digest::digest_bytes(capability_id.as_bytes());
    format!("mcp.{}", &digest[..40])
}

/// Reproduces the capability-host discovery hash for one tool schema so the
/// session layer's schema-drift check sees the exact pinned identity.
fn mcp_schema_hash(schema: &Value) -> String {
    let bytes = serde_json::to_vec(schema).unwrap_or_default();
    format!("sha256:{}", super::digest::digest_bytes(&bytes))
}

#[cfg(test)]
pub(crate) fn file_tool_capability_binding(
    tool: &StoredFileToolBindingV1,
    descriptor: &CapabilityDescriptor,
) -> Result<CapabilityBindingV1, WorkflowPipelineError> {
    file_tool_capability_binding_with_nodes(tool, descriptor, vec![TOOL_NODE_TYPE.to_owned()])
}

pub(crate) fn file_tool_capability_binding_with_nodes(
    tool: &StoredFileToolBindingV1,
    descriptor: &CapabilityDescriptor,
    allowed_node_types: Vec<String>,
) -> Result<CapabilityBindingV1, WorkflowPipelineError> {
    let descriptor_capability_id = if tool.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
        &tool.internal_id
    } else {
        &tool.capability_id
    };
    if descriptor.capability_id != *descriptor_capability_id {
        return Err(WorkflowPipelineError::IncompleteEvidence);
    }
    let binding_capability_id = if tool.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
        stable(&tool.internal_id)?
    } else {
        stable(&tool.capability_id)?
    };
    Ok(CapabilityBindingV1 {
        capability_id: binding_capability_id,
        adapter_id: stable(match tool.capability_id.as_str() {
            "tool.workspace_instructions" => "adapter.workspace_instructions",
            image_tools::READ => "adapter.image.read",
            image_tools::SCREENSHOT => "adapter.screenshot",
            SKILL_CAPABILITY_ID => "adapter.skills.read",
            "tool.context" => "adapter.context.read",
            FILE_READ_CAPABILITY_ID => FILE_READ_ADAPTER_ID,
            FILE_SEARCH_CAPABILITY_ID => FILE_SEARCH_ADAPTER_ID,
            FILE_LIST_CAPABILITY_ID => FILE_LIST_ADAPTER_ID,
            FILE_GREP_CAPABILITY_ID => FILE_GREP_ADAPTER_ID,
            FILE_EDIT_CAPABILITY_ID => FILE_EDIT_ADAPTER_ID,
            FILE_WRITE_CAPABILITY_ID => FILE_WRITE_ADAPTER_ID,
            SHELL_CAPABILITY_ID => SHELL_ADAPTER_ID,
            id if jobs::is_job(id) => "adapter.host-tools.jobs",
            PYTHON_CAPABILITY_ID => PYTHON_ADAPTER_ID,
            TODO_CAPABILITY_ID => TODO_ADAPTER_ID,
            GOAL_CAPABILITY_ID => GOAL_ADAPTER_ID,
            ASK_USER_CAPABILITY_ID => ASK_USER_ADAPTER_ID,
            BROWSE_CAPABILITY_ID => BROWSE_ADAPTER_ID,
            WEB_SEARCH_CAPABILITY_ID => WEB_SEARCH_ADAPTER_ID,
            WEB_FETCH_CAPABILITY_ID => WEB_FETCH_ADAPTER_ID,
            WEB_EXTRACT_CAPABILITY_ID => WEB_EXTRACT_ADAPTER_ID,
            TELEGRAM_NOTIFY_CAPABILITY_ID => TELEGRAM_NOTIFY_ADAPTER_ID,
            SUBAGENT_CAPABILITY_ID => SUBAGENT_ADAPTER_ID,
            id if is_subagent_tool(id) => SUBAGENT_ADAPTER_ID,
            id if id.starts_with(MCP_CAPABILITY_PREFIX) => MCP_ADAPTER_ID,
            id if id.starts_with(crate::runtime::comfyui::COMFYUI_CAPABILITY_PREFIX) => {
                crate::runtime::comfyui::COMFYUI_ADAPTER_ID
            }
            _ => return Err(WorkflowPipelineError::IncompleteEvidence),
        })?,
        adapter_version: descriptor.version.clone(),
        descriptor_hash: descriptor.version_hash.clone(),
        extension: None,
        required_isolation_profile: descriptor.required_isolation.clone(),
        enabled: true,
        compatible: true,
        approval: if tool.requires_approval {
            ApprovalRequirement::PerInvocation
        } else {
            ApprovalRequirement::Never
        },
        allowed_node_types,
    })
}

#[derive(Clone)]
pub(crate) struct FileToolAuthorityRuntimeV1 {
    pub(crate) approvals: super::approvals::ApprovalStore,
    projects: ProjectCoordinator,
    records: Arc<ToolRecordStore>,
    ledger: Arc<LocalInvocationLedger>,
    host: Arc<CapabilityHost>,
    descriptors: BTreeMap<String, CapabilityDescriptor>,
    web: WebTools,
    images: super::images::ChatImageStore,
    web_documents: super::web_documents::WebDocumentStore,
    lease_authority: Arc<ToolLeaseAuthority>,
    pub(crate) mcp: Arc<McpToolRuntimeV1>,
    jobs: Arc<jobs::JobRegistry>,
    /// Account-scoped provider limits observed by any pass or child of a Chat.
    provider_limits: super::provider_limits::ProviderLimitRegistryV1,
    generation: ProcessGeneration,
    core_key: Arc<CoreAuthenticationKey>,
}

impl FileToolAuthorityRuntimeV1 {
    pub(crate) fn job_stopper(&self) -> super::cancellation::JobStopper {
        let jobs = Arc::downgrade(&self.jobs);
        Arc::new(move |owner| {
            if let Some(jobs) = jobs.upgrade() {
                jobs.stop_all(owner);
            }
        })
    }
    /// The account-scoped provider limit this Chat already observed.
    pub(crate) fn provider_limit(&self, chat_id: &str) -> Option<String> {
        self.provider_limits.notice(chat_id)
    }
    /// Record the first account-scoped limit so every sibling stops dispatching.
    pub(crate) fn record_provider_limit(&self, chat_id: &str, provider_text: &str) {
        self.provider_limits.record(chat_id, provider_text);
    }
    #[cfg(test)]
    pub(super) fn recorded_exchanges(&self) -> Result<Vec<Value>, String> {
        self.records
            .events("pipeline.model-tool-exchange")
            .map_err(|e| e.to_string())
    }
    pub(crate) fn set_web_renderer(
        &mut self,
        renderer: Arc<dyn aworkit_capability_host::WebRendererPort>,
    ) {
        self.web = self.web.clone().with_renderer(renderer);
    }

    pub(crate) fn open(
        database: &Path,
        images: super::images::ChatImageStore,
        projects: ProjectCoordinator,
        host: Arc<CapabilityHost>,
        descriptors: BTreeMap<String, CapabilityDescriptor>,
        generation: ProcessGeneration,
        core_key: Arc<CoreAuthenticationKey>,
        credential_store: Arc<dyn PlatformCredentialStorePort>,
    ) -> Result<Self, WorkflowPipelineError> {
        Ok(Self {
            projects,
            records: Arc::new(ToolRecordStore::open(database)?),
            approvals: super::approvals::ApprovalStore::open(database)
                .map_err(WorkflowPipelineError::Store)?,
            ledger: Arc::new(LocalInvocationLedger::open_scoped(
                database,
                TOOL_BROKER_CHAT_ID,
                TOOL_HOST_DESTINATION,
                TOOL_WORKER_DESTINATION,
            )?),
            host,
            descriptors,
            web: WebTools::production(),
            images,
            web_documents: super::web_documents::WebDocumentStore::new(
                database
                    .parent()
                    .ok_or_else(|| invalid_tool("web document root unavailable"))?
                    .join("web-documents"),
            ),
            lease_authority: Arc::new(ToolLeaseAuthority::new(generation, credential_store)),
            mcp: Arc::new(McpToolRuntimeV1::new(generation)),
            jobs: jobs::JobRegistry::open(
                database
                    .parent()
                    .ok_or_else(|| invalid_tool("job root unavailable"))?
                    .join("shell-jobs"),
            )
            .map_err(WorkflowPipelineError::Store)?,
            provider_limits: super::provider_limits::ProviderLimitRegistryV1::default(),
            generation,
            core_key,
        })
    }

    #[cfg(test)]
    pub(crate) fn bind(
        &self,
        context: FrozenFileToolAuthorityContextV1,
    ) -> BoundFileToolAuthorityV1 {
        let stream = Arc::new(RunEventStream::new(
            context.request_id.to_string(),
            context.run_id.to_string(),
            super::semantic_events::ephemeral_semantic_event_committer(),
            CancellationToken::default(),
        ));
        self.bind_with_run_events(context, stream)
    }

    pub(crate) fn bind_with_run_events(
        &self,
        context: FrozenFileToolAuthorityContextV1,
        run_events: Arc<RunEventStream>,
    ) -> BoundFileToolAuthorityV1 {
        debug_assert!(run_events.belongs_to(context.request_id.as_str(), context.run_id.as_str()));
        self.jobs
            .attach(&context.chat_id, context.cancellation.clone());
        BoundFileToolAuthorityV1 {
            runtime: self.clone(),
            context,
            run_events,
            steering_node: None,
            resident: false,
        }
    }

    /// Replaces the production web runtime only for deterministic pipeline
    /// tests that must cross the real capability-host boundary without making
    /// an external network request.
    #[cfg(test)]
    pub(crate) fn set_web_tools_for_test(&mut self, web: WebTools) {
        self.web = web;
    }

    /// Latest durable Run task list recorded by the todo tool, if any.
    pub(crate) fn todo_state(
        &self,
        run_id: &StableId,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        self.records.todo_state(run_id)
    }

    /// Latest durable Chat goal for one explicit Run. A cleared snapshot is
    /// returned as-is; callers use `goal::is_live` to filter it.
    pub(crate) fn goal_state_for(
        &self,
        run_id: &StableId,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        self.records.goal_state(run_id)
    }

    /// Records a user-issued goal snapshot for one Run. The desktop command path
    /// writes the same immutable snapshots the goal tool writes, so the next
    /// Agent pass injects the updated objective without any model turn.
    pub(crate) fn record_goal_state_for(
        &self,
        run_id: &StableId,
        goal: &Value,
    ) -> Result<(), WorkflowPipelineError> {
        self.records.record_goal_state(run_id, goal)
    }

    /// The user's recorded answer to one question, if there is one. The resume
    /// path records it and the suspended tool call reads it, so an answer is
    /// delivered exactly once and an unanswered question is never answered for
    /// the user.
    pub(crate) fn question_answer_for(
        &self,
        question_id: &str,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        self.records.question_answer(question_id)
    }

    /// Records one user answer before the suspended pass resumes.
    pub(crate) fn record_question_answer_for(
        &self,
        question_id: &str,
        answer: &Value,
    ) -> Result<(), WorkflowPipelineError> {
        self.records.record_question_answer(question_id, answer)
    }
}

/// Core-side owner of one-use tool credential leases. Only secret-free
/// metadata crosses into the frozen binding; plaintext exists solely in the
/// materializer during the admitted host invocation.
struct ToolLeaseAuthority {
    generation: ProcessGeneration,
    store: Arc<dyn PlatformCredentialStorePort>,
    brokers: Mutex<BTreeMap<String, SecretBroker>>,
}

impl ToolLeaseAuthority {
    fn new(generation: ProcessGeneration, store: Arc<dyn PlatformCredentialStorePort>) -> Self {
        Self {
            generation,
            store,
            brokers: Mutex::new(BTreeMap::new()),
        }
    }

    fn prepare(
        &self,
        secret: Option<&StoredToolSecretBindingV1>,
        invocation_id: &StableId,
        run_id: &StableId,
        lease_ids: &[StableId],
    ) -> Result<(), WorkflowPipelineError> {
        let Some(secret) = secret else {
            return if lease_ids.is_empty() {
                Ok(())
            } else {
                Err(WorkflowPipelineError::IncompleteEvidence)
            };
        };
        if lease_ids.len() != 1 {
            return Err(WorkflowPipelineError::IncompleteEvidence);
        }
        let expected = tool_lease_id(invocation_id, secret)?;
        if lease_ids[0] != expected {
            return Err(WorkflowPipelineError::IncompleteEvidence);
        }
        let mut brokers = self.brokers.lock().map_err(|_| {
            WorkflowPipelineError::Host("tool credential lease lock poisoned".into())
        })?;
        if brokers.contains_key(expected.as_str()) {
            return Ok(());
        }
        let mut broker = SecretBroker::with_store(self.store.clone());
        broker
            .restore_credential_metadata(CredentialMetadataV1 {
                credential: CredentialRef(secret.credential_ref.clone()),
                field_names: secret.field_names.clone(),
                revision: secret.revision,
            })
            .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
        broker
            .issue_scoped(ScopedLeaseRequestV1 {
                lease_id: expected.clone(),
                credential: CredentialRef(secret.credential_ref.clone()),
                decision_id: invocation_id.clone(),
                invocation_id: invocation_id.clone(),
                run_id: run_id.clone(),
                audience_generation: self.generation,
                permitted_fields: BTreeSet::from([secret.field.clone()]),
                ttl: Duration::from_secs(180),
                maximum_uses: 1,
            })
            .map_err(|error| WorkflowPipelineError::Host(error.to_string()))?;
        brokers.insert(expected.as_str().to_owned(), broker);
        Ok(())
    }

    fn redeem(
        &self,
        request: &HostRedeemLeaseRequestV1,
    ) -> Result<HostSecretDeliveryV1, SecretMaterializationError> {
        let mut brokers = self
            .brokers
            .lock()
            .map_err(|_| SecretMaterializationError::ChannelUnavailable)?;
        let broker = brokers
            .get_mut(request.lease_id.as_str())
            .ok_or(SecretMaterializationError::LeaseDenied)?;
        let delivery = broker
            .redeem_scoped(&CoreRedeemLeaseRequestV1 {
                lease_id: request.lease_id.clone(),
                decision_id: request.decision_id.clone(),
                invocation_id: request.invocation_id.clone(),
                audience_generation: request.host_generation,
                requested_fields: request.requested_fields.clone(),
            })
            .map_err(|_| SecretMaterializationError::LeaseDenied)?;
        Ok(HostSecretDeliveryV1 {
            fields: delivery.into_fields(),
        })
    }

    fn revoke(&self, lease_id: &StableId) -> Result<(), SecretMaterializationError> {
        let mut brokers = self
            .brokers
            .lock()
            .map_err(|_| SecretMaterializationError::ChannelUnavailable)?;
        if let Some(mut broker) = brokers.remove(lease_id.as_str()) {
            broker.revoke(lease_id);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ToolSecretLeaseClient {
    authority: Arc<ToolLeaseAuthority>,
}

impl SecretLeaseClientV1 for ToolSecretLeaseClient {
    fn redeem(
        &self,
        request: &HostRedeemLeaseRequestV1,
    ) -> Result<HostSecretDeliveryV1, SecretMaterializationError> {
        self.authority.redeem(request)
    }

    fn revoke(&self, lease_id: &StableId) -> Result<(), SecretMaterializationError> {
        self.authority.revoke(lease_id)
    }
}

struct PreparedToolLeaseIssuer {
    authority: Arc<ToolLeaseAuthority>,
    secret: Option<StoredToolSecretBindingV1>,
}

impl InvocationLeasePortV1 for PreparedToolLeaseIssuer {
    fn issue_for_dispatch(
        &self,
        proposal: &WorkerInvocationProposalV1,
        _manifest: &AuthorityManifest,
        invocation_id: &StableId,
    ) -> Result<Vec<StableId>, BrokerError> {
        let Some(secret) = &self.secret else {
            return Ok(Vec::new());
        };
        let lease_id =
            tool_lease_id(invocation_id, secret).map_err(|_| BrokerError::Unavailable)?;
        self.authority
            .prepare(
                Some(secret),
                invocation_id,
                &proposal.run_id,
                std::slice::from_ref(&lease_id),
            )
            .map_err(|_| BrokerError::Unavailable)?;
        Ok(vec![lease_id])
    }

    fn revoke_uncommitted(&self, lease_ids: &[StableId]) -> Result<(), BrokerError> {
        for lease_id in lease_ids {
            self.authority
                .revoke(lease_id)
                .map_err(|_| BrokerError::Unavailable)?;
        }
        Ok(())
    }
}

fn tool_lease_id(
    invocation_id: &StableId,
    secret: &StoredToolSecretBindingV1,
) -> Result<StableId, WorkflowPipelineError> {
    digest_id(
        "lease.tool",
        &format!(
            "{}:{}:{}:{}",
            invocation_id, secret.credential_ref, secret.field, secret.revision
        ),
    )
}

#[derive(Clone)]
pub(crate) struct FrozenFileToolAuthorityContextV1 {
    /// A native child may use existing permissions but cannot request new approval.
    pub delegation: Option<StableId>,
    pub chat_id: String,
    pub approvals: super::approvals::ApprovalContext,
    pub review_messages: Vec<super::pipeline::WorkflowMessageV1>,
    pub manifest: AuthorityManifestV1,
    pub run_id: StableId,
    pub request_id: StableId,
    pub node_id: StableId,
    pub workspace: WorkspaceBindingV1,
    pub project_branch: Option<String>,
    pub bindings: Vec<StoredFileToolBindingV1>,
    pub deadline_epoch_millis: u64,
    /// The frozen model gateway plus its binding identity, used only by the
    /// subagent tool to run the bounded child loop inside the dispatch.
    pub model_gateway: Option<Arc<FrozenModelGateway>>,
    pub model_binding_id: Option<String>,
    pub model_version_hash: Option<String>,
    pub model_context: Value,
    pub maximum_tool_output_bytes: usize,
    /// Frozen core-attested MCP manifests bound to this Run, keyed by server
    /// id. Sessions open on demand with exact binding-drift protection.
    pub mcp_manifests: BTreeMap<String, McpServerManifestV1>,
    /// The frozen pass cancellation token; the MCP dispatch watcher forwards
    /// it to session-scoped cancellation when the pass is cancelled.
    pub cancellation: CancellationToken,
}

pub(crate) struct BoundFileToolAuthorityV1 {
    runtime: FileToolAuthorityRuntimeV1,
    context: FrozenFileToolAuthorityContextV1,
    run_events: Arc<RunEventStream>,
    steering_node: Option<String>,
    /// This pass belongs to an unattended Resident, so no capability may park
    /// it waiting for a person.
    resident: bool,
}

impl ModelToolInvocationPortV1 for BoundFileToolAuthorityV1 {
    fn outstanding_jobs(&self) -> Result<Option<String>, String> {
        self.runtime.jobs.completion_notice(&self.context.chat_id)
    }
    fn stop_unkept_jobs(&self) {
        self.runtime.jobs.stop_unkept(&self.context.chat_id);
    }
    fn pending_delegation_reports(&self) -> Result<Option<String>, String> {
        self.pending_child_reports()
    }
    fn provider_limit_notice(&self) -> Option<String> {
        self.runtime.provider_limit(&self.context.chat_id)
    }
    fn record_provider_limit(&self, provider_text: &str) {
        self.runtime
            .record_provider_limit(&self.context.chat_id, provider_text);
    }
    fn note_provider_failure(&self, class: &str, provider_text: &str, reaction: &str) {
        // Committed as evidence before the next dispatch, so Run details shows
        // both why the call failed and what was done about it.
        let _ = self.run_events.context_event(
            "context.provider-failure",
            serde_json::json!({
                "class": class,
                "providerText": provider_text,
                "reaction": reaction,
                "chatId": self.context.chat_id,
            }),
        );
    }
    fn close_pass(&self) {
        self.cancel_live_children();
    }
    fn legacy_context_identity(&self) -> bool {
        self.context
            .model_context
            .as_object()
            .is_none_or(|m| m.is_empty())
    }
    fn manage_model_context(
        &self,
        gateway: &aworkit_capability_host::FrozenModelGateway,
        plan: &aworkit_capability_host::ModelResolutionPlanV1,
        outer: &StableId,
        through: usize,
        agent: Option<&super::model_tool_loop::AgentContextV1>,
        request: &mut aworkit_capability_host::ModelToolRequestV1,
        cancellation: &CancellationToken,
        trigger: super::compaction::Trigger,
    ) -> Result<super::compaction::Preparation, String> {
        if let Some(agent) = agent {
            self.register_delegation_scope(outer, agent, request)?;
        }
        self.manage_context(
            gateway,
            plan,
            outer,
            through,
            agent,
            request,
            cancellation,
            trigger,
        )
    }
    fn record_context_usage(
        &self,
        outer: &StableId,
        agent: Option<&super::model_tool_loop::AgentContextV1>,
        request: &aworkit_capability_host::ModelToolRequestV1,
        input: u64,
        output: u64,
        assistant_tokens: u64,
    ) -> Result<(), String> {
        self.context_usage(outer, agent, request, input, output, assistant_tokens)
    }
    fn record_text_context(
        &self,
        input: &Value,
        context: &aworkit_capability_host::ModelToolRequestV1,
    ) {
        self.run_events.record_text_context(input, context);
    }
    fn observe_parent_turn(
        &self,
        input: &Value,
        exchanges: &[aworkit_capability_host::ModelToolExchangeV1],
    ) {
        self.run_events.record_parent_turn(input, exchanges);
    }
    fn prepare_automatic_context(
        &self,
        outer: &StableId,
        after_exchanges: usize,
        agent: &super::model_tool_loop::AgentContextV1,
        request: &mut aworkit_capability_host::ModelToolRequestV1,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        self.workspace_context(outer, after_exchanges, agent, request, cancellation)
    }
    fn revise_model_context(
        &self,
        request: &mut aworkit_capability_host::ModelToolRequestV1,
    ) -> Result<(), String> {
        self.run_events.revise_model_context(request)
    }

    fn project_context(&self) -> Option<Value> {
        Some(json!({
            "name":self.context.approvals.project_name,
            "directory":self.context.workspace.root,
            "branch":self.context.project_branch,
        }))
    }

    fn prepare_context(
        &self,
        outer: &StableId,
        after_exchanges: usize,
        definitions: &[ModelToolDefinitionV1],
        cancellation: &CancellationToken,
    ) -> Result<Vec<aworkit_capability_host::ModelToolContextV1>, String> {
        let mut messages =
            self.skill_context(outer, after_exchanges, definitions, true, cancellation)?;
        // The goal is constant within one pass, so it is injected once at the
        // head of the pass rather than repeated on every tool turn.
        if after_exchanges == 0
            && definitions
                .iter()
                .any(|definition| definition.capability_id == GOAL_CAPABILITY_ID)
        {
            let goal = self.goal_state().map_err(|error| error.to_string())?;
            if let Some(goal) = goal.filter(goal::is_live) {
                messages.push(goal::context_message(&goal));
            }
        }
        Ok(messages)
    }

    fn invoke(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, String> {
        self.invoke_v1(outer_invocation_id, turn, call, cancellation)
            .map_err(|error| error.to_string())
    }

    fn invoke_extended(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
    ) -> Result<ToolInvokeV1, String> {
        match self.invoke_v1(outer_invocation_id, turn, call, cancellation) {
            Ok(settled) => Ok(ToolInvokeV1::Settled(settled)),
            Err(WorkflowPipelineError::ToolApproval(challenge)) => {
                Ok(ToolInvokeV1::Approval(challenge))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn resolve(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        response: &ApprovalResponseV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, String> {
        self.resolve_invoke_v1(outer_invocation_id, turn, call, response, cancellation)
            .map_err(|error| error.to_string())
    }

    fn commit_exchange(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        exchange: &ModelToolExchangeV1,
    ) -> Result<(), String> {
        self.runtime
            .records
            .record_exchange(outer_invocation_id, turn, exchange)
            .map_err(|error| error.to_string())
    }
}

impl BoundFileToolAuthorityV1 {
    /// Latest durable Chat goal recorded by the goal tool for this binding's
    /// Run. A cleared snapshot is returned as-is; callers filter with
    /// `goal::is_live`.
    pub(crate) fn goal_state(&self) -> Result<Option<Value>, WorkflowPipelineError> {
        self.runtime.goal_state_for(&self.context.run_id)
    }

    fn invoke_v1(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        self.run_events.publish_tool_started(call);
        let result = self.invoke_v1_with_delivery(outer_invocation_id, turn, call, cancellation);
        self.publish_tool_outcome(call, &result);
        result.and_then(|settled| {
            self.compress_settlement(outer_invocation_id, call, settled, cancellation)
        })
    }

    /// Child entry point. Every invocation now uses the same scoped delivery,
    /// so both sibling Chats and child tools remain independent.
    pub(crate) fn invoke_v1_scoped(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        self.invoke_v1(outer_invocation_id, turn, call, cancellation)
    }

    /// Marks this pass as an unattended Resident pass.
    ///
    /// The tool loop then refuses every capability that would suspend the Run
    /// for a person, and compaction keeps each pass whole. A Chat never sets it.
    pub(crate) fn with_resident(mut self, resident: bool) -> Self {
        self.resident = resident;
        self
    }

    fn invoke_v1_with_delivery(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        // A Resident has no user to answer. Even when a stale frozen list, a
        // restored continuation or a delegation still offers the capability,
        // the call settles as a reported tool error the model can act on: it
        // never suspends the pass and never ends it.
        if self.resident && super::resident::is_forbidden_capability(&call.capability_id) {
            return Err(invalid_tool(&super::resident::capability_refusal(
                &call.capability_id,
            )));
        }
        let (broker, proposal, replayed) =
            self.prepare_broker(outer_invocation_id, turn, call, None)?;
        let proposal_id = proposal.proposal_id.clone();
        let decision = broker
            .propose(
                &legacy_manifest(&self.context.manifest),
                proposal,
                current_epoch_millis(),
            )
            .map_err(broker_error)?;
        if let Some(settled) = self.settle_question(call, decision.clone()) {
            return settled;
        }
        match decision {
            BrokerDecisionV1::AwaitingApproval(challenge) => self.review_tool_approval(
                outer_invocation_id,
                turn,
                call,
                &proposal_id,
                challenge,
                cancellation,
            ),
            _ => self.complete_broker_decision(
                broker,
                &proposal_id,
                decision,
                replayed,
                call,
                cancellation,
                outer_invocation_id,
                turn,
                None,
            ),
        }
    }

    fn resolve_invoke_v1(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        response: &ApprovalResponseV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        self.run_events.publish_tool_started(call);
        let result =
            self.resolve_invoke_v1_inner(outer_invocation_id, turn, call, response, cancellation);
        self.publish_tool_outcome(call, &result);
        result.and_then(|settled| {
            self.compress_settlement(outer_invocation_id, call, settled, cancellation)
        })
    }

    fn resolve_invoke_v1_inner(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        response: &ApprovalResponseV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        self.resolve_invoke_v1_with_delivery(
            outer_invocation_id,
            turn,
            call,
            response,
            cancellation,
        )
    }

    fn resolve_invoke_v1_with_delivery(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        response: &ApprovalResponseV1,
        cancellation: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        let (broker, proposal, replayed) =
            self.prepare_broker(outer_invocation_id, turn, call, None)?;
        let proposal_id = proposal.proposal_id.clone();
        let decision = broker
            .propose(
                &legacy_manifest(&self.context.manifest),
                proposal,
                current_epoch_millis(),
            )
            .map_err(broker_error)?;
        if let Some(settled) = self.settle_question(call, decision.clone()) {
            return settled;
        }
        let decision = match decision {
            BrokerDecisionV1::AwaitingApproval(_) => {
                // A replayed proposal yields the pending challenge; resolve it
                // with the committed user decision.
                broker
                    .resolve_approval(&legacy_manifest(&self.context.manifest), response)
                    .map_err(broker_error)?
            }
            other => other,
        };
        match decision {
            BrokerDecisionV1::Denied => {
                // The rejection is durably recorded by the broker; the model
                // receives an explicit denial result.
                let reason = if self.context.delegation.is_some() {
                    subagent::APPROVAL_HANDOFF.to_owned()
                } else {
                    self.denial_reason(&response.invocation_id)?
                };
                let denied = SettledModelToolCallV1 {
                    result: ModelToolResultV1 {
                        images: Vec::new(),
                        call_id: call.call_id.clone(),
                        content: json!({
                            "error": if self.context.delegation.is_some() { "parent_approval_required" } else { "user_rejected" },
                            "detail": reason,
                        }),
                        is_error: true,
                    },
                    activity: WorkflowToolActivityV1 {
                        call_id: call.call_id.clone(),
                        invocation_id: response.invocation_id.clone(),
                        capability_id: call.capability_id.clone(),
                        path: String::new(),
                        status: "denied".into(),
                        summary: reason,
                        outcome_hash: String::new(),
                        replayed: false,
                    },
                };
                self.records_denied_outcome(
                    &response.invocation_id,
                    call,
                    &denied.result.content,
                    &denied.activity.summary,
                )?;
                Ok(denied)
            }
            _ => self.complete_broker_decision(
                broker,
                &proposal_id,
                decision,
                replayed,
                call,
                cancellation,
                outer_invocation_id,
                turn,
                Some(response),
            ),
        }
    }

    fn publish_tool_outcome(
        &self,
        call: &ModelToolCallV1,
        result: &Result<SettledModelToolCallV1, WorkflowPipelineError>,
    ) {
        match result {
            Ok(settled) => self.run_events.publish_tool_terminal(
                call,
                &settled.activity.status,
                settled.activity.summary.clone(),
                serde_json::to_value(&settled.result).unwrap_or(Value::Null),
            ),
            Err(WorkflowPipelineError::ToolApproval(challenge)) => {
                self.run_events
                    .publish_tool_waiting(call, challenge.summary.clone(), Value::Null);
            }
            Err(error) => self.run_events.publish_tool_terminal(
                call,
                "failed",
                error.to_string(),
                json!({"error": error.to_string()}),
            ),
        }
    }

    fn records_denied_outcome(
        &self,
        invocation_id: &StableId,
        call: &ModelToolCallV1,
        result: &Value,
        summary: &str,
    ) -> Result<(), WorkflowPipelineError> {
        self.records_settled_outcome(invocation_id, call, result, summary, true)
    }

    /// Records one settled outcome that never reached an executor, so a replayed
    /// resume re-delivers it instead of running anything again.
    fn records_settled_outcome(
        &self,
        invocation_id: &StableId,
        call: &ModelToolCallV1,
        result: &Value,
        summary: &str,
        is_error: bool,
    ) -> Result<(), WorkflowPipelineError> {
        if self.runtime.records.outcome(invocation_id)?.is_some() {
            return Ok(());
        }
        self.runtime
            .records
            .record_outcome(&ToolOutcomeRecordV1 {
                schema_version: 1,
                invocation_id: invocation_id.clone(),
                call_id: call.call_id.clone(),
                capability_id: call.capability_id.clone(),
                path: String::new(),
                run_id: None,
                resolved_path: None,
                result: result.clone(),
                is_error,
                summary: summary.to_owned(),
            })
            .map(|_| ())
    }

    /// Settles a question capability, or leaves it to the approval path.
    ///
    /// A question tool never reaches an executor. The first attempt suspends
    /// with the question; the resumed attempt finds the answer the user already
    /// recorded and settles the same call with it. Recording the answer before
    /// the resume is what makes it deliverable exactly once, and a question
    /// with no recorded answer is never answered for the user.
    fn settle_question(
        &self,
        call: &ModelToolCallV1,
        decision: BrokerDecisionV1,
    ) -> Option<Result<SettledModelToolCallV1, WorkflowPipelineError>> {
        if !is_question_tool(&call.capability_id) {
            return None;
        }
        Some(self.settle_question_inner(call, decision))
    }

    fn settle_question_inner(
        &self,
        call: &ModelToolCallV1,
        decision: BrokerDecisionV1,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        let BrokerDecisionV1::AwaitingApproval(challenge) = decision else {
            return Err(invalid_tool(
                "a question capability is always answered by the user",
            ));
        };
        let asked = question::challenge(call).map_err(|error| invalid_tool(&error))?;
        let invocation_id = challenge.invocation_id.clone();
        let Some(recorded) = self
            .runtime
            .records
            .question_answer(invocation_id.as_str())?
        else {
            // No answer yet: suspend with the question itself. The graph pass
            // commits this as a question rather than an authority decision.
            self.run_events.publish_tool_waiting(
                call,
                "Waiting for the user's answer.".into(),
                json!({"question": asked}),
            );
            let mut pending = tool_approval_challenge(&challenge, call);
            // A question is displayed as the question the model wrote, not as
            // the approval copy of its tool call: the user answers the prompt,
            // and the raw `tool.ask_user` arguments are not the question.
            let (title, prompt) = question::suspension_copy(&asked);
            pending.title = bounded_activity_text(title);
            pending.summary = bounded_activity_text(prompt);
            pending.question = Some(asked);
            return Err(WorkflowPipelineError::ToolApproval(pending));
        };
        let answer: question::QuestionAnswerV1 =
            serde_json::from_value(recorded).map_err(|error| {
                WorkflowPipelineError::Store(format!(
                    "recorded question answer is invalid: {error}"
                ))
            })?;
        question::validate_answer(&asked, &answer).map_err(WorkflowPipelineError::Store)?;
        let (content, summary) = question::result(&asked, &answer);
        self.records_settled_outcome(&invocation_id, call, &content, &summary, false)?;
        Ok(SettledModelToolCallV1 {
            result: ModelToolResultV1 {
                images: Vec::new(),
                call_id: call.call_id.clone(),
                content,
                is_error: false,
            },
            activity: WorkflowToolActivityV1 {
                call_id: call.call_id.clone(),
                invocation_id,
                capability_id: call.capability_id.clone(),
                path: String::new(),
                status: "completed".into(),
                summary,
                outcome_hash: String::new(),
                replayed: false,
            },
        })
    }

    /// Handles an MCP call the peer suspended with `input_required`.
    ///
    /// The first time, the peer's own question is committed as a durable
    /// question suspension, exactly like `tool.ask_user`: the answer is recorded
    /// before the resume, and an unanswered question is never answered on the
    /// user's behalf. The resumed attempt re-enters here, finds the recorded
    /// answer, and dispatches the continuation the peer asked for.
    #[allow(clippy::too_many_arguments)]
    fn settle_or_continue_mcp_input(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        invocation_id: &StableId,
        outcome_hash: String,
        replayed: bool,
        pending: McpPendingInputV1,
        cancellation: &CancellationToken,
        approval: Option<&ApprovalResponseV1>,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        let Some(asked) = mcp_question(&pending) else {
            // The peer asked for something the question surface cannot render.
            // Say exactly that instead of reporting a tool failure.
            return Ok(SettledModelToolCallV1 {
                result: ModelToolResultV1 {
                    images: Vec::new(),
                    call_id: call.call_id.clone(),
                    content: json!({"error": pending.message}),
                    is_error: true,
                },
                activity: WorkflowToolActivityV1 {
                    call_id: call.call_id.clone(),
                    invocation_id: invocation_id.clone(),
                    capability_id: call.capability_id.clone(),
                    path: String::new(),
                    status: "failed".into(),
                    summary: bounded_activity_text(pending.message.clone()),
                    outcome_hash,
                    replayed,
                },
            });
        };
        if self
            .runtime
            .records
            .question_answer(invocation_id.as_str())?
            .is_none()
        {
            self.run_events.publish_tool_waiting(
                call,
                "Waiting for the user's answer to the MCP server.".into(),
                json!({"question": asked}),
            );
            let now = current_epoch_millis();
            let challenge = ToolApprovalChallengeV1 {
                filesystem: None,
                project_scope: None,
                decision_id: invocation_id.to_string(),
                invocation_id: invocation_id.to_string(),
                nonce: digest_id("question.nonce", &format!("{invocation_id}:{now}"))?.to_string(),
                expires_epoch_millis: now.saturating_add(TOOL_APPROVAL_TTL_MILLIS),
                capability_id: call.capability_id.clone(),
                call_id: call.call_id.clone(),
                title: bounded_activity_text(
                    asked
                        .title
                        .clone()
                        .unwrap_or_else(|| "Answer the MCP server".to_owned()),
                ),
                summary: bounded_activity_text(asked.prompt.clone()),
                question: Some(asked),
            };
            return Err(WorkflowPipelineError::ToolApproval(challenge));
        }
        // The answer is durable: continue the suspended call as a distinct,
        // explicitly requested dispatch bound to the call it continues.
        let (broker, proposal, _) =
            self.prepare_broker(outer_invocation_id, turn, call, Some(invocation_id))?;
        let proposal_id = proposal.proposal_id.clone();
        let decision = broker
            .propose(
                &legacy_manifest(&self.context.manifest),
                proposal,
                current_epoch_millis(),
            )
            .map_err(broker_error)?;
        let decision = match decision {
            // The continuation is a distinct dispatch, so a binding that needs
            // per-invocation approval is approved on its own: answering the
            // peer's question is not consent to run the tool.
            BrokerDecisionV1::AwaitingApproval(challenge)
                if approval
                    .is_some_and(|approval| approval.invocation_id == challenge.invocation_id) =>
            {
                broker
                    .resolve_approval(
                        &legacy_manifest(&self.context.manifest),
                        approval.expect("checked above"),
                    )
                    .map_err(broker_error)?
            }
            BrokerDecisionV1::AwaitingApproval(challenge) => {
                return Err(WorkflowPipelineError::ToolApproval(
                    tool_approval_challenge(&challenge, call),
                ));
            }
            other => other,
        };
        self.complete_broker_decision(
            broker,
            &proposal_id,
            decision,
            false,
            call,
            cancellation,
            outer_invocation_id,
            turn,
            approval,
        )
    }

    fn prepare_broker(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        continuation_of: Option<&StableId>,
    ) -> Result<(DurableInvocationBroker, WorkerInvocationProposalV1, bool), WorkflowPipelineError>
    {
        self.runtime
            .projects
            .revalidate_workspace_v1(&self.context.workspace)
            .map_err(|error| WorkflowPipelineError::Authority(error.to_string()))?;
        revalidate_optional_branch(
            &self.context.workspace,
            self.context.project_branch.as_deref(),
        )?;
        let binding = self
            .context
            .bindings
            .iter()
            .find(|binding| {
                binding.capability_id == call.capability_id && binding.provider_name == call.name
            })
            .ok_or_else(|| invalid_tool("provider requested an unbound tool"))?;
        // Tool argument validation is deferred to the execution path so a
        // malformed call settles as an ordinary tool result the model can
        // correct, instead of aborting the Agent node here.
        let expected_manifest_ref = if binding.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
            binding.internal_id.as_str()
        } else {
            binding.capability_id.as_str()
        };
        let manifest_binding = self
            .context
            .manifest
            .capability_bindings
            .iter()
            .find(|candidate| candidate.capability_id.as_str() == expected_manifest_ref)
            .cloned()
            .ok_or(WorkflowPipelineError::AuthorityDenied)?;
        if !manifest_binding.enabled || !manifest_binding.compatible {
            return Err(WorkflowPipelineError::AuthorityDenied);
        }
        let record = self.prepare_invocation_record(
            outer_invocation_id,
            turn,
            call,
            binding,
            manifest_binding,
            continuation_of,
        )?;
        let proposal = record.proposal.clone();
        let secret = record.binding.secret.clone();
        let replayed = self.runtime.records.record_invocation(&record)?;
        Ok((
            DurableInvocationBroker::new(self.runtime.ledger.clone(), TOOL_APPROVAL_TTL_MILLIS)
                .with_lease_port(Arc::new(PreparedToolLeaseIssuer {
                    authority: self.runtime.lease_authority.clone(),
                    secret,
                })),
            proposal,
            replayed,
        ))
    }

    fn complete_broker_decision(
        &self,
        broker: DurableInvocationBroker,
        proposal_id: &StableId,
        decision: BrokerDecisionV1,
        replayed: bool,
        call: &ModelToolCallV1,
        cancellation: &CancellationToken,
        outer_invocation_id: &StableId,
        turn: u32,
        approval: Option<&ApprovalResponseV1>,
    ) -> Result<SettledModelToolCallV1, WorkflowPipelineError> {
        if cancellation.is_cancelled() {
            return Err(WorkflowPipelineError::Host(
                "Agent tool loop was cancelled".into(),
            ));
        }
        let invocation_id = match decision {
            BrokerDecisionV1::DispatchReady(dispatch) => dispatch.invocation_id,
            BrokerDecisionV1::AlreadySettled(_) => self
                .runtime
                .ledger
                .invocation_for_proposal(proposal_id)?
                .ok_or(WorkflowPipelineError::IncompleteEvidence)?,
            BrokerDecisionV1::Denied => return Err(WorkflowPipelineError::AuthorityDenied),
            BrokerDecisionV1::AwaitingApproval(_) => {
                return Err(WorkflowPipelineError::ApprovalRequired);
            }
        };
        self.reconcile_outcome(&broker, &invocation_id)?;
        if self.runtime.ledger.settlement(&invocation_id)?.is_none() {
            let host = FileToolHostPortV1 {
                runtime: self.runtime.clone(),
                context: self.context.clone(),
                run_events: self.run_events.clone(),
            };
            // Other Chats and nested agents may own pending dispatches. Only
            // this invocation may be delivered or classified as interrupted.
            let delivery = broker.deliver_pending_dispatch_for(&invocation_id, &host);
            self.reconcile_outcome(&broker, &invocation_id)?;
            if self.runtime.ledger.settlement(&invocation_id)?.is_none() {
                return Err(broker_error(
                    delivery.err().unwrap_or(BrokerError::IncompleteState),
                ));
            }
        }
        let (outcome_hash, uncertain) = self
            .runtime
            .ledger
            .settlement(&invocation_id)?
            .ok_or(WorkflowPipelineError::IncompleteEvidence)?;
        if uncertain {
            return Err(WorkflowPipelineError::Host(
                "project-file tool outcome is uncertain; automatic replay is forbidden".into(),
            ));
        }
        let outcome = self
            .runtime
            .records
            .outcome(&invocation_id)?
            .filter(|outcome| canonical_hash(outcome).ok().as_deref() == Some(&outcome_hash));
        let _ = broker.deliver_worker_results(&CommittedToolResultAckV1);
        let Some(outcome) = outcome else {
            if is_definitely_not_started_settlement_v1(&outcome_hash, uncertain) {
                // A definite pre-execution rejection has no possible side
                // effect and is durably settled by the broker. Return it as a
                // failed tool result so the model can recover or explain it;
                // uncertain and incomplete settlements remain fatal below.
                return Ok(definitely_not_started_tool_result(
                    call,
                    invocation_id,
                    outcome_hash,
                    replayed,
                ));
            }
            return Err(WorkflowPipelineError::IncompleteEvidence);
        };
        if let Some(pending) = mcp_pending_input(&outcome.result) {
            return self.settle_or_continue_mcp_input(
                outer_invocation_id,
                turn,
                call,
                &invocation_id,
                outcome_hash,
                replayed,
                pending,
                cancellation,
                approval,
            );
        }
        Ok(SettledModelToolCallV1 {
            result: ModelToolResultV1 {
                images: image_tools::result_images(
                    &call.capability_id,
                    &outcome.result,
                    outcome.is_error,
                )?,
                call_id: call.call_id.clone(),
                content: outcome.result.clone(),
                is_error: outcome.is_error,
            },
            activity: WorkflowToolActivityV1 {
                call_id: call.call_id.clone(),
                invocation_id,
                capability_id: call.capability_id.clone(),
                path: bounded_activity_text(outcome.path),
                status: if outcome.is_error {
                    "failed"
                } else {
                    "completed"
                }
                .into(),
                summary: bounded_activity_text(outcome.summary),
                outcome_hash,
                replayed,
            },
        })
    }

    fn prepare_invocation_record(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        call: &ModelToolCallV1,
        binding: &StoredFileToolBindingV1,
        manifest_binding: CapabilityBindingV1,
        continuation_of: Option<&StableId>,
    ) -> Result<ToolInvocationRecordV1, WorkflowPipelineError> {
        // A continuation is a distinct proposal on purpose: the peer asked for a
        // second round, so it is authorized and dispatched as its own invocation
        // while `continuationOf` binds it to the call it continues.
        let payload = json!({
            "arguments": call.arguments,
            "configurationHash": binding.configuration_hash,
            "workspaceIdentity": self.context.workspace.identity,
            "projectBranch": self.context.project_branch,
            "continuationOf": continuation_of,
        });
        let proposal_id = digest_id(
            "proposal.tool",
            &format!(
                "{}:{turn}:{}:{}",
                outer_invocation_id.as_str(),
                call.call_id,
                canonical_hash(&payload)?
            ),
        )?;
        let mut record = ToolInvocationRecordV1 {
            file_access: None,
            schema_version: 1,
            outer_invocation_id: outer_invocation_id.clone(),
            turn,
            call: call.clone(),
            proposal: WorkerInvocationProposalV1 {
                proposal_id,
                run_id: self.context.run_id.clone(),
                node_id: self.context.node_id.clone(),
                attempt: 1,
                capability_id: if binding.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
                    stable(&binding.internal_id)?
                } else {
                    stable(&binding.capability_id)?
                },
                payload_hash: canonical_hash(&payload)?,
            },
            payload,
            authority_manifest_id: self.context.manifest.manifest_id.clone(),
            manifest_binding,
            workspace: self.context.workspace.clone(),
            project_branch: self.context.project_branch.clone(),
            binding: binding.clone(),
            deadline_epoch_millis: self.context.deadline_epoch_millis,
            continuation_of: continuation_of.cloned(),
        };
        file_access::freeze_record(&mut record, &self.runtime)?;
        Ok(record)
    }

    fn reconcile_outcome(
        &self,
        broker: &DurableInvocationBroker,
        invocation_id: &StableId,
    ) -> Result<(), WorkflowPipelineError> {
        let Some(outcome) = self.runtime.records.outcome(invocation_id)? else {
            return Ok(());
        };
        let events = self
            .runtime
            .ledger
            .events(invocation_id)
            .map_err(broker_error)?;
        if events
            .iter()
            .any(|event| matches!(event, InvocationLedgerEventV1::Settled { .. }))
        {
            return Ok(());
        }
        let attempted = events
            .iter()
            .any(|event| matches!(event, InvocationLedgerEventV1::DispatchAttempted { .. }));
        if !attempted {
            return Err(WorkflowPipelineError::IncompleteEvidence);
        }
        if !events
            .iter()
            .any(|event| matches!(event, InvocationLedgerEventV1::DispatchAccepted { .. }))
        {
            broker
                .accept_dispatch(invocation_id)
                .map_err(broker_error)?;
        }
        if let Some(outbox) = self
            .runtime
            .ledger
            .pending_dispatches()
            .map_err(broker_error)?
            .into_iter()
            .find(|entry| entry.dispatch.invocation_id == *invocation_id)
        {
            broker
                .mark_dispatch_delivered(&outbox.outbox_id)
                .map_err(broker_error)?;
        }
        broker
            .settle(invocation_id, canonical_hash(&outcome)?, false)
            .map_err(broker_error)
    }
}

fn definitely_not_started_tool_result(
    call: &ModelToolCallV1,
    invocation_id: StableId,
    outcome_hash: String,
    replayed: bool,
) -> SettledModelToolCallV1 {
    const DETAIL: &str = "Tool invocation was rejected before execution started.";
    SettledModelToolCallV1 {
        result: ModelToolResultV1 {
            images: Vec::new(),
            call_id: call.call_id.clone(),
            content: json!({
                "error": "tool_not_started",
                "detail": DETAIL,
            }),
            is_error: true,
        },
        activity: WorkflowToolActivityV1 {
            call_id: call.call_id.clone(),
            invocation_id,
            capability_id: call.capability_id.clone(),
            path: String::new(),
            status: "failed".into(),
            summary: DETAIL.into(),
            outcome_hash,
            replayed,
        },
    }
}

struct FileToolHostPortV1 {
    runtime: FileToolAuthorityRuntimeV1,
    context: FrozenFileToolAuthorityContextV1,
    run_events: Arc<RunEventStream>,
}

impl ApprovedHostDispatchPortV1 for FileToolHostPortV1 {
    fn dispatch(&self, dispatch: &ApprovedDispatchV1) -> Result<DeliveryAcceptanceV1, BrokerError> {
        let record = match self.runtime.records.invocation_for_dispatch(dispatch) {
            Ok(Some(record)) => record,
            Ok(None) => return Ok(DeliveryAcceptanceV1::RejectedDefinitelyNotStarted),
            Err(_) => return Ok(DeliveryAcceptanceV1::Ambiguous),
        };
        if record.call.capability_id.starts_with(MCP_CAPABILITY_PREFIX) {
            return self.dispatch_mcp(record, dispatch);
        }
        // A ComfyUI workflow descriptor is generated from Settings, so - like an
        // MCP function - it never enters the frozen registry and dispatch stays
        // in process, re-deriving and re-checking the frozen identity first.
        if crate::runtime::comfyui::is_comfyui_workflow_capability(&record.call.capability_id) {
            return self.dispatch_comfyui(record, dispatch);
        }
        let descriptor = self
            .runtime
            .descriptors
            .get(record.call.capability_id.as_str())
            .ok_or(BrokerError::IdentityConflict)?;
        if record.authority_manifest_id != dispatch.manifest_id
            || dispatch.payload_hash != record.proposal.payload_hash
            || dispatch.capability_id != record.proposal.capability_id
            || canonical_hash(&record.payload).ok().as_deref()
                != Some(dispatch.payload_hash.as_str())
            || record.manifest_binding.capability_id != dispatch.capability_id
            || record.manifest_binding.adapter_version != descriptor.version
            || (record.manifest_binding.descriptor_hash != descriptor.version_hash
                && !subagent::compatibility::accepts_legacy(
                    &record.binding,
                    descriptor,
                    &record.manifest_binding.descriptor_hash,
                ))
        {
            return Err(BrokerError::IdentityConflict);
        }
        match &record.binding.secret {
            None if dispatch.lease_ids.is_empty() => {}
            Some(secret) if dispatch.lease_ids.len() == 1 => {
                let expected = tool_lease_id(&dispatch.invocation_id, secret)
                    .map_err(|_| BrokerError::Unavailable)?;
                if dispatch.lease_ids[0] != expected {
                    return Err(BrokerError::IdentityConflict);
                }
                self.runtime
                    .lease_authority
                    .prepare(
                        Some(secret),
                        &dispatch.invocation_id,
                        &record.proposal.run_id,
                        &dispatch.lease_ids,
                    )
                    .map_err(|_| BrokerError::Unavailable)?;
            }
            _ => return Err(BrokerError::IdentityConflict),
        }
        if self
            .runtime
            .projects
            .revalidate_workspace_v1(&record.workspace)
            .is_err()
            || revalidate_optional_branch(&record.workspace, record.project_branch.as_deref())
                .is_err()
        {
            return Ok(DeliveryAcceptanceV1::RejectedDefinitelyNotStarted);
        }
        // A known compatible legacy binding retains its persisted authority.
        // The trusted host envelope targets the installed adapter; the stored
        // binding still enforces its original child scope and call arguments.
        let mut envelope = ApprovedInvocationEnvelopeV1 {
            schema_version: SchemaVersion::V1,
            invocation_id: dispatch.invocation_id.clone(),
            decision_id: dispatch.invocation_id.clone(),
            host_generation: self.runtime.generation,
            capability_id: descriptor.capability_id.clone(),
            adapter_version: descriptor.version.clone(),
            binding_hash: descriptor.version_hash.clone(),
            extension: None,
            required_isolation_profile: descriptor.required_isolation.clone(),
            kind: descriptor.kind,
            enforced_scopes: vec![scope_for(&descriptor.capability_id).to_owned()],
            deadline_epoch_millis: record.deadline_epoch_millis,
            cancellation_token: digest_id("cancel.tool", dispatch.invocation_id.as_str())
                .map_err(|_| BrokerError::Unavailable)?,
            lease_handles: dispatch.lease_ids.clone(),
            max_output_bytes: descriptor.max_output_bytes,
            payload: record.payload.clone(),
            core_authentication_tag: String::new(),
        };
        envelope
            .sign(self.runtime.core_key.as_slice())
            .map_err(|_| BrokerError::Unavailable)?;
        let dispatcher = FileToolDispatcherV1 {
            projects: self.runtime.projects.clone(),
            records: self.runtime.records.clone(),
            web: self.runtime.web.clone(),
            runtime: self.runtime.clone(),
            context: self.context.clone(),
            run_events: self.run_events.clone(),
            record,
            secret_client: ToolSecretLeaseClient {
                authority: self.runtime.lease_authority.clone(),
            },
        };
        match self
            .runtime
            .host
            .dispatch_v1(&envelope, current_epoch_millis(), &dispatcher)
        {
            Ok(receipt) if receipt.output.as_ref().is_some_and(Result::is_ok) => {
                Ok(if receipt.admission.duplicate {
                    DeliveryAcceptanceV1::AlreadyAccepted
                } else {
                    DeliveryAcceptanceV1::Accepted
                })
            }
            Ok(receipt) if receipt.output.is_none() => {
                if self
                    .runtime
                    .records
                    .outcome(&dispatch.invocation_id)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    Ok(DeliveryAcceptanceV1::AlreadyAccepted)
                } else {
                    Ok(DeliveryAcceptanceV1::Ambiguous)
                }
            }
            Ok(_) => Ok(DeliveryAcceptanceV1::Ambiguous),
            Err(_) => Ok(DeliveryAcceptanceV1::RejectedDefinitelyNotStarted),
        }
    }
}

struct FileToolDispatcherV1 {
    projects: ProjectCoordinator,
    records: Arc<ToolRecordStore>,
    web: WebTools,
    runtime: FileToolAuthorityRuntimeV1,
    context: FrozenFileToolAuthorityContextV1,
    run_events: Arc<RunEventStream>,
    record: ToolInvocationRecordV1,
    secret_client: ToolSecretLeaseClient,
}

impl AdmittedInvocationDispatcherV1 for FileToolDispatcherV1 {
    type Output = Result<ToolOutcomeRecordV1, WorkflowPipelineError>;

    fn dispatch(
        &self,
        envelope: &ApprovedInvocationEnvelopeV1,
        _admission: &AdmissionReceipt,
        cancellation: &CancellationToken,
    ) -> Self::Output {
        let cancellation = cancellation.linked_to(&self.context.cancellation);
        let outcome = self.execute(envelope, &cancellation);
        self.records.record_outcome(&outcome)?;
        self.runtime
            .jobs
            .acknowledge(&self.context.chat_id, &outcome.result)
            .map_err(WorkflowPipelineError::Store)?;
        Ok(outcome)
    }
}

impl FileToolHostPortV1 {
    /// Dispatches an MCP tool call without the capability host: the session
    /// manager is the execution boundary for server-defined tools, and their
    /// descriptors exist only for authority-binding identity. The durable
    /// broker already committed the authority decision; here the call executes
    /// exactly once (an existing outcome short-circuits redelivery) and the
    /// settlement records immediately after.
    fn dispatch_mcp(
        &self,
        record: ToolInvocationRecordV1,
        dispatch: &ApprovedDispatchV1,
    ) -> Result<DeliveryAcceptanceV1, BrokerError> {
        if record.authority_manifest_id != dispatch.manifest_id
            || dispatch.payload_hash != record.proposal.payload_hash
            || dispatch.capability_id != record.proposal.capability_id
            || canonical_hash(&record.payload).ok().as_deref()
                != Some(dispatch.payload_hash.as_str())
            || record.manifest_binding.capability_id != dispatch.capability_id
            || !dispatch.lease_ids.is_empty()
        {
            return Err(BrokerError::IdentityConflict);
        }
        if self
            .runtime
            .projects
            .revalidate_workspace_v1(&record.workspace)
            .is_err()
            || revalidate_optional_branch(&record.workspace, record.project_branch.as_deref())
                .is_err()
        {
            return Ok(DeliveryAcceptanceV1::RejectedDefinitelyNotStarted);
        }
        if self
            .runtime
            .records
            .outcome(&dispatch.invocation_id)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(DeliveryAcceptanceV1::AlreadyAccepted);
        }
        let cancellation_token = digest_id("cancel.mcp", dispatch.invocation_id.as_str())
            .map_err(|_| BrokerError::Unavailable)?;
        let server_id = match &record.binding.limit {
            StoredFileToolLimitV1::Mcp { server_id, .. } => {
                StableId::parse(server_id.clone()).map_err(|_| BrokerError::Unavailable)?
            }
            _ => return Err(BrokerError::IdentityConflict),
        };
        let envelope = ApprovedInvocationEnvelopeV1 {
            schema_version: SchemaVersion::V1,
            invocation_id: dispatch.invocation_id.clone(),
            decision_id: dispatch.invocation_id.clone(),
            host_generation: self.runtime.generation,
            capability_id: record.call.capability_id.clone(),
            adapter_version: record.manifest_binding.adapter_version.clone(),
            binding_hash: record.manifest_binding.descriptor_hash.clone(),
            extension: None,
            required_isolation_profile: record.manifest_binding.required_isolation_profile.clone(),
            kind: CapabilityKind::Mcp,
            enforced_scopes: vec![MCP_SCOPE.to_owned()],
            deadline_epoch_millis: record.deadline_epoch_millis,
            cancellation_token: cancellation_token.clone(),
            lease_handles: Vec::new(),
            max_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            payload: record.payload.clone(),
            core_authentication_tag: String::new(),
        };
        let dispatcher = FileToolDispatcherV1 {
            projects: self.runtime.projects.clone(),
            records: self.runtime.records.clone(),
            web: self.runtime.web.clone(),
            runtime: self.runtime.clone(),
            context: self.context.clone(),
            run_events: self.run_events.clone(),
            record,
            secret_client: ToolSecretLeaseClient {
                authority: self.runtime.lease_authority.clone(),
            },
        };
        let cancellation = self
            .runtime
            .mcp
            .register_dispatch_token(&cancellation_token)
            .map_err(|_| BrokerError::Unavailable)?;
        // Session-scoped cancellation: when the frozen pass is cancelled the
        // in-flight MCP call is cancelled through the reserved control path.
        // On normal completion the scoped token fires and the watcher exits
        // without touching the settled invocation.
        let watcher = {
            let runtime = self.runtime.clone();
            let pass_cancellation = self.context.cancellation.clone();
            let scoped_done = cancellation.clone();
            let token_id = cancellation_token.clone();
            let invocation_id = dispatch.invocation_id.clone();
            let run_id = dispatcher.record.proposal.run_id.clone();
            std::thread::spawn(move || {
                loop {
                    if pass_cancellation.is_cancelled() {
                        let _ = runtime.mcp.cancel_dispatch(
                            &run_id,
                            &token_id,
                            &server_id,
                            &invocation_id,
                        );
                        return;
                    }
                    if scoped_done.is_cancelled() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
        };
        let linked = cancellation.linked_to(&self.context.cancellation);
        let outcome = dispatcher.execute(&envelope, &linked);
        cancellation.cancel();
        self.runtime
            .mcp
            .unregister_dispatch_token(&cancellation_token);
        let _ = watcher.join();
        dispatcher
            .records
            .record_outcome(&outcome)
            .map_err(|_| BrokerError::Unavailable)?;
        Ok(DeliveryAcceptanceV1::Accepted)
    }

    /// Executes one in-process ComfyUI workflow capability.
    ///
    /// The descriptor was generated from Settings at freeze time rather than
    /// compiled into the frozen registry, so the exact frozen identity is
    /// re-derived here and must match the manifest before the workflow runs.
    fn dispatch_comfyui(
        &self,
        record: ToolInvocationRecordV1,
        dispatch: &ApprovedDispatchV1,
    ) -> Result<DeliveryAcceptanceV1, BrokerError> {
        if record.authority_manifest_id != dispatch.manifest_id
            || dispatch.payload_hash != record.proposal.payload_hash
            || dispatch.capability_id != record.proposal.capability_id
            || canonical_hash(&record.payload).ok().as_deref()
                != Some(dispatch.payload_hash.as_str())
            || record.manifest_binding.capability_id != dispatch.capability_id
            || !dispatch.lease_ids.is_empty()
        {
            return Err(BrokerError::IdentityConflict);
        }
        let descriptor = comfyui_tool_descriptor(&record.call.capability_id)
            .map_err(|_| BrokerError::IdentityConflict)?;
        if record.manifest_binding.adapter_version != descriptor.version
            || record.manifest_binding.descriptor_hash != descriptor.version_hash
        {
            return Err(BrokerError::IdentityConflict);
        }
        if self
            .runtime
            .projects
            .revalidate_workspace_v1(&record.workspace)
            .is_err()
            || revalidate_optional_branch(&record.workspace, record.project_branch.as_deref())
                .is_err()
        {
            return Ok(DeliveryAcceptanceV1::RejectedDefinitelyNotStarted);
        }
        if self
            .runtime
            .records
            .outcome(&dispatch.invocation_id)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(DeliveryAcceptanceV1::AlreadyAccepted);
        }
        let envelope = ApprovedInvocationEnvelopeV1 {
            schema_version: SchemaVersion::V1,
            invocation_id: dispatch.invocation_id.clone(),
            decision_id: dispatch.invocation_id.clone(),
            host_generation: self.runtime.generation,
            capability_id: record.call.capability_id.clone(),
            adapter_version: descriptor.version.clone(),
            binding_hash: descriptor.version_hash.clone(),
            extension: None,
            required_isolation_profile: descriptor.required_isolation.clone(),
            kind: descriptor.kind,
            enforced_scopes: vec![crate::runtime::comfyui::COMFYUI_RUN_SCOPE.to_owned()],
            deadline_epoch_millis: record.deadline_epoch_millis,
            cancellation_token: digest_id("cancel.comfyui", dispatch.invocation_id.as_str())
                .map_err(|_| BrokerError::Unavailable)?,
            lease_handles: Vec::new(),
            max_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            payload: record.payload.clone(),
            core_authentication_tag: String::new(),
        };
        let dispatcher = FileToolDispatcherV1 {
            projects: self.runtime.projects.clone(),
            records: self.runtime.records.clone(),
            web: self.runtime.web.clone(),
            runtime: self.runtime.clone(),
            context: self.context.clone(),
            run_events: self.run_events.clone(),
            record,
            secret_client: ToolSecretLeaseClient {
                authority: self.runtime.lease_authority.clone(),
            },
        };
        let outcome = dispatcher.execute(&envelope, &self.context.cancellation);
        dispatcher
            .records
            .record_outcome(&outcome)
            .map_err(|_| BrokerError::Unavailable)?;
        Ok(DeliveryAcceptanceV1::Accepted)
    }
}

impl FileToolDispatcherV1 {
    fn execute(
        &self,
        envelope: &ApprovedInvocationEnvelopeV1,
        cancellation: &CancellationToken,
    ) -> ToolOutcomeRecordV1 {
        let path = self
            .record
            .call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_owned();
        if cancellation.is_cancelled() {
            return self.failed_outcome(
                envelope,
                path,
                "Tool invocation stopped before execution.".into(),
            );
        }
        let materialized = match self.materialize_secret(envelope) {
            Ok(value) => value,
            Err(error) => {
                return self.failed_outcome(
                    envelope,
                    path,
                    format!("tool credential lease materialization failed: {error}"),
                );
            }
        };
        let credential_text = match self.credential_text(&materialized) {
            Ok(value) => value,
            Err(error) => return self.failed_outcome(envelope, path, error),
        };
        let result: Result<(Value, String), String> = (|| {
            // Frozen argument validation is the recoverable execution boundary:
            // a malformed call becomes a tool result error the model can retry.
            validate_call_arguments(&self.record.binding, &self.record.call.arguments)
                .map_err(|error| error.to_string())?;
            self.projects
                .revalidate_workspace_v1(&self.record.workspace)
                .map_err(|error| error.to_string())?;
            revalidate_optional_branch(
                &self.record.workspace,
                self.record.project_branch.as_deref(),
            )
            .map_err(|error| error.to_string())?;
            let allow_write = matches!(
                self.record.binding.limit,
                StoredFileToolLimitV1::Edit { .. } | StoredFileToolLimitV1::Write { .. }
            );
            let files = if let Some(access) = &self.record.file_access {
                access
                    .as_ref()
                    .map_err(Clone::clone)?
                    .open(&self.projects, allow_write)?
            } else {
                ProjectFiles::new(FileAuthority {
                    root: self.record.workspace.root.clone(),
                    allow_write,
                })
                .map_err(|error| error.to_string())?
            };
            let file_path = self
                .record
                .file_access
                .as_ref()
                .and_then(|access| access.as_ref().ok())
                .map_or_else(|| PathBuf::from(&path), |access| access.path.clone());
            self.projects
                .revalidate_workspace_v1(&self.record.workspace)
                .map_err(|error| error.to_string())?;
            revalidate_optional_branch(
                &self.record.workspace,
                self.record.project_branch.as_deref(),
            )
            .map_err(|error| error.to_string())?;
            match &self.record.binding.limit {
                StoredFileToolLimitV1::ImageRead | StoredFileToolLimitV1::LocalImageRead | StoredFileToolLimitV1::Screenshot => self.acquire_image(&files, cancellation),
                StoredFileToolLimitV1::Context { maximum_bytes } => self.retrieve_context(*maximum_bytes, cancellation),
                StoredFileToolLimitV1::WorkspaceInstructions { .. } => Err("automatic context plugins are prepared by the Agent lifecycle and cannot be invoked".into()),
                StoredFileToolLimitV1::Skill { configuration } => {
                    let name = self.record.call.arguments["name"]
                        .as_str()
                        .ok_or("skill name must be a string")?;
                    let content = aworkit_capability_host::skills::load(
                        configuration,
                        Some(&self.record.workspace.root),
                        name,
                        false,
                        cancellation,
                    )?
                    .ok_or_else(|| format!("skill \"{name}\" is unknown or no longer available"))?;
                    let value = serde_json::to_value(content).map_err(|e| e.to_string())?;
                    Ok((value, format!("Loaded skill {name}.")))
                }
                StoredFileToolLimitV1::Read { .. } | StoredFileToolLimitV1::Search { .. }
                | StoredFileToolLimitV1::List { .. } | StoredFileToolLimitV1::Grep { .. }
                | StoredFileToolLimitV1::Edit { .. } | StoredFileToolLimitV1::Write { .. } =>
                    self.execute_file(&files, &file_path, &path, cancellation),
                // One behaviour everywhere: host shell and host Python always run
                // as supervised jobs. Their lifetime ends at exit, an explicit
                // stop, or an output limit - never at a wall-clock deadline.
                // `timeout_seconds` is retained only so older frozen records keep
                // decoding; it is no longer a deadline.
                StoredFileToolLimitV1::Shell {
                    timeout_seconds: _,
                    maximum_output_bytes,
                } => self.start_shell_job(
                    Duration::from_secs(10),
                    *maximum_output_bytes,
                    false,
                    cancellation,
                ),
                StoredFileToolLimitV1::Job { operation } => {
                    self.execute_job(operation, envelope, cancellation)
                }
                StoredFileToolLimitV1::Python {
                    timeout_seconds: _,
                    maximum_output_bytes,
                } => return self.start_python_job(
                    Duration::from_secs(10),
                    *maximum_output_bytes,
                    false,
                    cancellation,
                ),
                StoredFileToolLimitV1::AskUser | StoredFileToolLimitV1::Browse => {
                    // A question is answered by the user, never executed. The
                    // question path settles it before dispatch; reaching the
                    // executor means the suspension was bypassed.
                    Err("a question is answered by the user and is never executed".into())
                }
                StoredFileToolLimitV1::Todo => {
                    let todos = self.record.call.arguments["todos"].clone();
                    self.records
                        .record_todo_state(&self.record.proposal.run_id, &todos)
                        .map_err(|error| error.to_string())?;
                    // Publish the list as a canonical fact as soon as the call
                    // settles. Waiting for the command to settle left the UI
                    // with nothing to show for the whole run.
                    self.run_events
                        .context_event("tool.todo", json!({"todos": todos}))
                        .map_err(|error| error.to_string())?;
                    let value = json!({"todos": todos});
                    Ok((value, "Updated the Run task list.".to_owned()))
                }
                StoredFileToolLimitV1::Goal => {
                    let run_id = &self.record.proposal.run_id;
                    let current = self
                        .records
                        .goal_state(run_id)
                        .map_err(|error| error.to_string())?;
                    let next = goal::apply(current.as_ref(), &self.record.call.arguments)?;
                    let summary = match next["status"].as_str() {
                        Some("completed") => "Completed the Chat goal.",
                        Some("cleared") => "Cleared the Chat goal.",
                        Some("active") => "Updated the Chat goal.",
                        _ => "Read the Chat goal.",
                    };
                    self.records
                        .record_goal_state(run_id, &next)
                        .map_err(|error| error.to_string())?;
                    // A read that found no goal is not a change, so it publishes
                    // nothing; every other transition is visible immediately.
                    if goal::is_live(&next) || next["status"].as_str() == Some("cleared") {
                        self.run_events
                            .context_event("tool.goal", json!({"goal": next}))
                            .map_err(|error| error.to_string())?;
                    }
                    Ok((next, summary.to_owned()))
                }
                StoredFileToolLimitV1::WebSearch { configuration } => {
                    let query = self.record.call.arguments["query"]
                        .as_str()
                        .ok_or_else(|| "query is invalid".to_owned())?;
                    let requested_limit =
                        self.record.call.arguments["limit"].as_u64().unwrap_or(5) as usize;
                    let mut invocation_configuration = configuration.clone();
                    invocation_configuration.maximum_results =
                        requested_limit.min(configuration.maximum_results);
                    let freshness_mode = match self.record.call.arguments["freshness"].as_str() {
                        None | Some("auto") => WebSearchFreshnessModeV1::Auto,
                        Some("current") => WebSearchFreshnessModeV1::Current,
                        Some("any") => WebSearchFreshnessModeV1::Any,
                        Some(_) => return Err("freshness is invalid".to_owned()),
                    };
                    let outcome = self
                        .web
                        .search_configured_with_freshness_v1(
                            query,
                            &invocation_configuration,
                            credential_text.as_deref().map(String::as_str),
                            freshness_mode,
                            cancellation,
                        )
                        .map_err(|error| error.to_string())?;
                    let results_len = outcome.results.len();
                    let backend = outcome.backend.clone();
                    let cached = outcome.cached;
                    let extraction_required = outcome.freshness.extraction_required;
                    let rescued_from = outcome.rescued_from.clone();
                    let value = serde_json::to_value(outcome)
                        .map_err(|error| format!("cannot encode web-search result: {error}"))?;
                    let route = rescued_from.map_or_else(
                        || backend.clone(),
                        |source| format!("{backend}, rescued from {source}"),
                    );
                    Ok((
                        value,
                        format!(
                            "Web search returned {results_len} result(s) via {route}{}{}.",
                            if cached { " from cache" } else { "" },
                            if extraction_required {
                                "; live page extraction is required before making a current-data claim"
                            } else {
                                ""
                            }
                        )
                        .trim()
                        .to_owned(),
                    ))
                }
                StoredFileToolLimitV1::TelegramNotify { chat_id } => {
                    if chat_id.is_empty() {
                        return Err(
                            "Telegram notification is not configured: enable the bot and pair a chat in Settings → Telegram"
                                .to_owned(),
                        );
                    }
                    let text = telegram_notify_text(&self.record.call.arguments)?;
                    let severity = self.record.call.arguments["severity"]
                        .as_str()
                        .unwrap_or("info")
                        .to_owned();
                    let token = credential_text.as_deref().ok_or_else(|| {
                        "Telegram notification has no bot token: store the bot token in Settings → Telegram".to_owned()
                    })?;
                    if cancellation.is_cancelled() {
                        return Err(
                            "Telegram notification was cancelled before it was sent".to_owned()
                        );
                    }
                    let transport = ReqwestTransport::new().map_err(|error| {
                        format!("Telegram notification transport is unavailable: {error}")
                    })?;
                    // One synchronous send inside the call: a successful result
                    // means Telegram accepted the message, and its id is evidence.
                    let sent = TelegramApi::new(transport, token)
                        .send_message(chat_id, &text)
                        .map_err(|error| redact_telegram_secret(&error.to_string(), token))?;
                    let value = json!({
                        "chatId": chat_id,
                        "messageId": sent.message_id,
                        "severity": severity,
                        "characters": text.chars().count(),
                    });
                    Ok((
                        value,
                        format!(
                            "Sent a Telegram notification to the paired chat (message {}).",
                            sent.message_id
                        ),
                    ))
                }
                StoredFileToolLimitV1::WebFetch {
                    maximum_download_bytes,
                    maximum_extract_bytes,
                    render_when_needed,
                } => self.run_web(
                    *maximum_download_bytes,
                    *maximum_extract_bytes,
                    *render_when_needed,
                    cancellation,
                ),
                StoredFileToolLimitV1::Mcp {
                    server_id,
                    tool_name,
                    // The stored hash records the interface this Chat was offered;
                    // dispatch uses the one the answering session advertises now.
                    schema_hash: _,
                } => self.run_mcp_tool(envelope, server_id, tool_name, cancellation),
                StoredFileToolLimitV1::ComfyUi {
                    endpoint,
                    workflow_path,
                    parameters,
                    timeout_seconds,
                } => self.run_comfyui_tool(
                    endpoint,
                    workflow_path,
                    parameters,
                    *timeout_seconds,
                    cancellation,
                ),
                StoredFileToolLimitV1::ComfyUiAuthoring { endpoint, .. } => self
                    .run_comfyui_authoring(
                        &self.record.binding.capability_id,
                        endpoint,
                        cancellation,
                    ),
                StoredFileToolLimitV1::ExternalAgent { .. } => {
                    self.run_external_agent(envelope, cancellation)
                }
                StoredFileToolLimitV1::Subagent { .. } => {
                    self.run_subagent(envelope, cancellation)
                }
                StoredFileToolLimitV1::SubagentFork { .. } => {
                    self.run_subagent_fork(envelope, cancellation)
                }
                StoredFileToolLimitV1::SubagentControl { operation, background } => {
                    self.run_subagent_control(
                        operation,
                        *background,
                        envelope,
                        cancellation,
                    )
                }
            }
        })();
        let result = result.and_then(|(mut value, summary)| {
            file_access::describe_result(&self.record, &mut value)?;
            Ok((value, summary))
        });
        match result {
            Ok((result, summary)) => ToolOutcomeRecordV1 {
                schema_version: 1,
                invocation_id: envelope.invocation_id.clone(),
                call_id: self.record.call.call_id.clone(),
                capability_id: self.record.call.capability_id.clone(),
                run_id: Some(self.record.proposal.run_id.clone()),
                resolved_path: Some(observed_file_path(&self.record, &path)),
                path,
                is_error: match self.record.binding.limit {
                    StoredFileToolLimitV1::WebFetch { .. } => web::unavailable(&result),
                    StoredFileToolLimitV1::Mcp { .. } => result["result"]["isError"] == true,
                    // A command the runtime killed (deadline or cancellation) is a
                    // failed invocation, not a command that merely returned non-zero;
                    // the model must be able to tell those apart.
                    StoredFileToolLimitV1::Job { .. } => !result["error"].is_null(),
                    StoredFileToolLimitV1::Shell { .. } | StoredFileToolLimitV1::Python { .. } => {
                        result["timedOut"] == true
                            || result["cancelled"] == true
                            || !result["error"].is_null()
                    }
                    _ => false,
                },
                result,
                summary,
            },
            Err(error) => ToolOutcomeRecordV1 {
                schema_version: 1,
                invocation_id: envelope.invocation_id.clone(),
                call_id: self.record.call.call_id.clone(),
                capability_id: self.record.call.capability_id.clone(),
                run_id: Some(self.record.proposal.run_id.clone()),
                resolved_path: Some(observed_file_path(&self.record, &path)),
                path,
                result: json!({
                    "error": bounded_activity_text(redact_tool_error(&materialized, &error))
                }),
                is_error: true,
                summary: bounded_activity_text(redact_tool_error(&materialized, &error)),
            },
        }
    }

    fn materialize_secret(
        &self,
        envelope: &ApprovedInvocationEnvelopeV1,
    ) -> Result<Option<aworkit_capability_host::SecretMaterializationV1>, String> {
        let Some(secret) = &self.record.binding.secret else {
            return if envelope.lease_handles.is_empty() {
                Ok(None)
            } else {
                Err("unexpected tool credential lease".into())
            };
        };
        let lease_id = envelope
            .lease_handles
            .first()
            .ok_or_else(|| "tool credential lease is missing".to_owned())?;
        if envelope.lease_handles.len() != 1 {
            return Err("tool received an invalid credential lease set".into());
        }
        SecretMaterializer::new(self.secret_client.clone())
            .materialize(&SecretMaterializationPlanV1 {
                decision_id: envelope.decision_id.clone(),
                invocation_id: envelope.invocation_id.clone(),
                host_generation: envelope.host_generation,
                lease: SecretLeaseHandleV1 {
                    lease_id: lease_id.clone(),
                },
                fields: vec![SecretFieldPlanV1 {
                    field: secret.field.clone(),
                    target: InjectionTargetV1::Header("Authorization".into()),
                }],
            })
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// The one materialized credential field of this invocation, when the
    /// frozen adapter redeems one. Web search calls it an API key and the
    /// Telegram notifier a bot token; the lease mechanics are identical.
    fn credential_text(
        &self,
        materialized: &Option<aworkit_capability_host::SecretMaterializationV1>,
    ) -> Result<Option<Zeroizing<String>>, String> {
        let Some(secret) = &self.record.binding.secret else {
            return Ok(None);
        };
        let bytes = materialized
            .as_ref()
            .and_then(|value| value.value(&secret.field))
            .ok_or_else(|| "tool credential field was not materialized".to_owned())?;
        String::from_utf8(bytes.to_vec())
            .map(Zeroizing::new)
            .map(Some)
            .map_err(|_| "tool credential field is not valid UTF-8".to_owned())
    }

    fn failed_outcome(
        &self,
        envelope: &ApprovedInvocationEnvelopeV1,
        path: String,
        error: String,
    ) -> ToolOutcomeRecordV1 {
        ToolOutcomeRecordV1 {
            schema_version: 1,
            invocation_id: envelope.invocation_id.clone(),
            call_id: self.record.call.call_id.clone(),
            capability_id: self.record.call.capability_id.clone(),
            run_id: Some(self.record.proposal.run_id.clone()),
            resolved_path: Some(observed_file_path(&self.record, &path)),
            path,
            result: json!({"error": error}),
            is_error: true,
            summary: bounded_activity_text(error.clone()),
        }
    }

    /// Executes one MCP tool call through the frozen per-Run session. The call
    /// settles inside the session manager (session-scoped in-flight bounds and
    /// per-invocation dedup); transport loss or schema drift surfaces as a
    /// failed call and is never replayed. The dispatch-scoped cancellation
    /// token fails the call closed before execution when already cancelled.
    ///
    /// A server that is not running right now is reported as exactly that, with
    /// what to do about it, because a development server — an editor or bridge
    /// process — is expected to be started and stopped while the Chat is alive.
    /// The Chat keeps the tool either way; starting the server is enough for the
    /// next call to reconnect.
    /// Builds the client results that continue a suspended MCP call.
    ///
    /// The suspended invocation's recorded outcome carries the peer's requests
    /// and opaque `requestState`; the recorded question answer supplies the
    /// values. Both are durable before this runs, so a replay resumes with the
    /// same answer instead of asking again.
    fn mcp_resume(&self, origin: &StableId, tool_name: &str) -> Result<McpInputResumeV1, String> {
        let outcome = self
            .records
            .outcome(origin)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("MCP continuation for '{tool_name}' lost its suspended request")
            })?;
        let pending = mcp_pending_input(&outcome.result).ok_or_else(|| {
            format!("MCP continuation for '{tool_name}' recorded no pending request")
        })?;
        let recorded = self
            .records
            .question_answer(origin.as_str())
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("MCP continuation for '{tool_name}' has no recorded answer"))?;
        let answer: question::QuestionAnswerV1 =
            serde_json::from_value(recorded).map_err(|error| error.to_string())?;
        let mut responses = BTreeMap::new();
        for request in &pending.requests {
            let response = match (request.kind, request.field.as_ref()) {
                (McpInputKindV1::Elicitation, Some(field)) if !answer.cancelled => match answer
                    .option_id
                    .clone()
                    .or_else(|| answer.free_text.clone())
                {
                    Some(value) => json!({
                        "action": "accept",
                        "content": { (field.clone()): value },
                    }),
                    None => json!({"action": "cancel"}),
                },
                // Every other request kind stays a refusal: the user cannot be
                // asked something this surface cannot render.
                _ => json!({"action": "cancel"}),
            };
            responses.insert(request.id.clone(), response);
        }
        Ok(McpInputResumeV1 {
            responses,
            request_state: pending.request_state,
        })
    }

    fn run_mcp_tool(
        &self,
        envelope: &ApprovedInvocationEnvelopeV1,
        server_id: &str,
        tool_name: &str,
        cancellation: &CancellationToken,
    ) -> Result<(Value, String), String> {
        if cancellation.is_cancelled() {
            return Err("MCP call was cancelled before execution".to_owned());
        }
        let server = stable(server_id).map_err(|error| error.to_string())?;
        // The Chat does not contact a server while preparing a pass, so this is
        // the moment it is reached. Production always opens the server from the
        // current Settings binding, never a command frozen into the Chat; a
        // scripted test peer keeps its exact manifest behavior.
        let opened = if self.runtime.mcp.uses_scripted_peer().unwrap_or(false) {
            let manifest = self.context.mcp_manifests.get(server_id).ok_or_else(|| {
                format!(
                    "MCP server '{server_id}' has no connection in this test Chat, so '{tool_name}' cannot be called"
                )
            })?;
            // Approval checkpoints retain the original host generation. Rebind
            // only this ephemeral host identity, keeping its binding hash.
            let mut manifest = manifest.clone();
            manifest.host_generation = self.runtime.generation;
            self.runtime
                .mcp
                .open_frozen(&self.record.proposal.run_id, &manifest, cancellation)
        } else {
            self.runtime.mcp.open_current(&server, cancellation)
        };
        opened.map_err(|error| {
            // Opening is the step that reaches the server: a closed editor,
            // bridge or misconfigured server fails here, and the next call
            // retries from current Settings, so the model is told what happened.
            format!(
                "MCP server '{server_id}' is not currently reachable, so '{tool_name}' was not called ({error}). Check Settings → MCP, or if that server is not running, start it (open the application it belongs to) and call this tool again; the Chat keeps the tool and reconnects automatically."
            )
        })?;
        // Dispatch against the interface the session advertises now. A server
        // the Chat had not reached until this call, or one whose tool changed
        // while the Chat lived, is called with its current schema instead of
        // being refused for differing from the stored copy.
        let schema_hash = self
            .runtime
            .mcp
            .advertised_schema_hash(&self.record.proposal.run_id, &server, tool_name)
            .ok_or_else(|| {
                format!(
                    "MCP server '{server_id}' is running but no longer provides tool '{tool_name}'"
                )
            })?;
        let resume = match self.record.continuation_of.as_ref() {
            Some(origin) => Some(self.mcp_resume(origin, tool_name)?),
            None => None,
        };
        let outcome = self
            .runtime
            .mcp
            .invoke(
                &self.record.proposal.run_id,
                &server,
                &McpCallV1 {
                    invocation_id: envelope.invocation_id.clone(),
                    kind: McpCallKindV1::Tool,
                    name: tool_name.to_owned(),
                    expected_schema_hash: Some(schema_hash),
                    arguments: self.record.call.arguments.clone(),
                    resume,
                },
                cancellation,
            )
            .map_err(|error| {
                if error.is_unreachable() {
                    return format!(
                        "MCP server '{server_id}' stopped responding while calling '{tool_name}' ({}); it may have been closed. Start it again and call this tool; the Chat keeps the tool and reconnects automatically.",
                        error.message()
                    );
                }
                format!("MCP {server_id}/{tool_name} failed: {}", error.message())
            })?;
        match outcome.result {
            Some(result) => {
                let mut result = super::mcp_tools::model_result(result);
                // MCP image blocks are binary attachments, not transcript text:
                // store them in the profile image store, replace each block with
                // its attachment handle or an explicit omission placeholder, so
                // base64 never reaches the durable result or the output bound.
                super::mcp_tools::project_image_blocks(&mut result, &self.runtime.images);
                let value = json!({
                    "server": server_id,
                    "tool": tool_name,
                    "result": result,
                    "progress": outcome.progress,
                });
                let status = if value["result"]["isError"] == true {
                    "reported an error"
                } else {
                    "completed"
                };
                Ok((value, format!("MCP {server_id}/{tool_name} {status}.")))
            }
            // The peer parked the call pending a client round trip. This value
            // is never shown to the model: the authority either suspends with
            // the peer's own question or continues the call with the answer.
            None if outcome.pending_input.is_some() => Ok((
                json!({
                    "status": "awaiting_client_input",
                    "server": server_id,
                    "tool": tool_name,
                    "pendingInput": outcome.pending_input,
                }),
                "The MCP server is waiting for an answer.".to_owned(),
            )),
            None => Err(format!(
                "MCP {server_id}/{tool_name} failed: {}",
                mcp_outcome_error(&outcome)
            )),
        }
    }
}
fn shell_program() -> Result<PathBuf, String> {
    #[cfg(windows)]
    let candidate = std::env::var_os("ComSpec")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .map(|root| root.join("System32").join("cmd.exe"))
        })
        .ok_or_else(|| "host shell executable is unavailable".to_owned())?;
    #[cfg(not(windows))]
    let candidate = PathBuf::from("/bin/sh");
    stable_executable(candidate, "host shell")
}

/// Resolves Aworkit's host Python interpreter: the configured
/// `AWORKIT_PYTHON_EXECUTABLE`, otherwise `python.exe`/`python3.exe` on `PATH`.
/// Aworkit does not bundle a Python runtime, so every Python-backed capability
/// — the Python tool and a locally started ComfyUI server — uses this same
/// resolution and the same named failure when no interpreter exists.
pub(crate) fn python_program() -> Result<PathBuf, String> {
    if let Some(configured) = std::env::var_os("AWORKIT_PYTHON_EXECUTABLE") {
        return stable_executable(PathBuf::from(configured), "host Python");
    }
    let names: &[&str] = if cfg!(windows) {
        &["python.exe", "python3.exe"]
    } else {
        &["python3", "python"]
    };
    let path = std::env::var_os("PATH")
        .ok_or_else(|| "host Python executable is unavailable: PATH is empty".to_owned())?;
    for directory in std::env::split_paths(&path) {
        for name in names {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return stable_executable(candidate, "host Python");
            }
        }
    }
    Err("host Python executable is unavailable; set AWORKIT_PYTHON_EXECUTABLE to an absolute interpreter path".into())
}

/// Converts one trusted host-tool executable choice into the exact absolute
/// filesystem identity required by the process authority boundary.
fn stable_executable(candidate: PathBuf, label: &str) -> Result<PathBuf, String> {
    if !candidate.is_absolute() {
        return Err(format!("{label} executable is not an absolute path"));
    }
    dunce::canonicalize(&candidate).map_err(|error| {
        format!(
            "cannot resolve {label} executable '{}': {error}",
            candidate.display()
        )
    })
}

fn content_hash_local(bytes: &[u8]) -> String {
    format!("sha256:{}", super::digest::digest_bytes(bytes))
}

/// The file location a durable tool outcome is keyed by: the resolved path the
/// frozen access classified, or the model-visible argument when none was
/// resolved. A read and a later edit of the same file must agree on this.
fn observed_file_path(record: &ToolInvocationRecordV1, argument: &str) -> String {
    record
        .file_access
        .as_ref()
        .and_then(|access| access.as_ref().ok())
        .map(|access| access.path.display().to_string())
        .unwrap_or_else(|| argument.to_owned())
}

/// The content one durable file tool result observed: what a later edit
/// compares the file against to tell a stale copy from wrong text.
#[derive(Clone, Debug, Eq, PartialEq)]
struct FileObservationV1 {
    content_hash: String,
    bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToolInvocationRecordV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_access: Option<Result<file_access::FileAccess, String>>,
    schema_version: u16,
    outer_invocation_id: StableId,
    turn: u32,
    call: ModelToolCallV1,
    proposal: WorkerInvocationProposalV1,
    payload: Value,
    authority_manifest_id: StableId,
    manifest_binding: CapabilityBindingV1,
    workspace: WorkspaceBindingV1,
    #[serde(default)]
    project_branch: Option<String>,
    binding: StoredFileToolBindingV1,
    deadline_epoch_millis: u64,
    /// Set when this invocation continues an MCP call the peer suspended with
    /// `input_required`. The id names the suspended invocation whose recorded
    /// question and `requestState` this dispatch answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continuation_of: Option<StableId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToolOutcomeRecordV1 {
    schema_version: u16,
    invocation_id: StableId,
    call_id: String,
    capability_id: String,
    path: String,
    /// Run and resolved file location this outcome observed, when it saw one.
    /// Additive: records written before file diagnostics existed omit them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<StableId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_path: Option<String>,
    result: Value,
    is_error: bool,
    summary: String,
}

#[derive(Clone)]
struct ToolRecordStore {
    cache: crate::runtime::record_cache::RecordCache,
    instruction_locks: Arc<Mutex<BTreeMap<String, std::sync::Weak<Mutex<()>>>>>,
    store: LocalHistoryStore,
    write_lock: Arc<Mutex<()>>,
}

impl ToolRecordStore {
    fn open(path: &Path) -> Result<Self, WorkflowPipelineError> {
        Ok(Self {
            cache: Default::default(),
            store: LocalHistoryStore::open(path).map_err(local_store_error)?,
            instruction_locks: Arc::new(Mutex::new(BTreeMap::new())),
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    fn record_invocation(
        &self,
        record: &ToolInvocationRecordV1,
    ) -> Result<bool, WorkflowPipelineError> {
        if let Some(existing) = self.invocation(&record.proposal.proposal_id)? {
            return if existing == *record {
                Ok(true)
            } else {
                Err(WorkflowPipelineError::Store(
                    "tool proposal identity was reused with changed frozen authority".into(),
                ))
            };
        }
        self.append(
            "pipeline.tool-invocation-prepared",
            &record.proposal.proposal_id,
            serde_json::to_value(record).map_err(json_error)?,
        )?;
        Ok(false)
    }

    fn record_outcome(&self, outcome: &ToolOutcomeRecordV1) -> Result<bool, WorkflowPipelineError> {
        if let Some(existing) = self.outcome(&outcome.invocation_id)? {
            return if existing == *outcome {
                Ok(true)
            } else {
                Err(WorkflowPipelineError::Store(
                    "tool outcome identity was reused with changed evidence".into(),
                ))
            };
        }
        self.append(
            "pipeline.tool-outcome",
            &digest_id("record.tool-outcome", outcome.invocation_id.as_str())?,
            serde_json::to_value(outcome).map_err(json_error)?,
        )?;
        Ok(false)
    }

    fn record_exchange(
        &self,
        outer_invocation_id: &StableId,
        turn: u32,
        exchange: &ModelToolExchangeV1,
    ) -> Result<(), WorkflowPipelineError> {
        let key = digest_id(
            "record.model-tool-exchange",
            &format!("{}:{turn}", outer_invocation_id.as_str()),
        )?;
        let value = json!({
            "schemaVersion": 1,
            "outerInvocationId": outer_invocation_id,
            "turn": turn,
            "exchange": exchange,
        });
        if let Some(existing) = self
            .events_matching("pipeline.model-tool-exchange", |candidate| {
                candidate["outerInvocationId"] == outer_invocation_id.as_str()
                    && candidate["turn"] == u64::from(turn)
            })?
            .into_iter()
            .find(|candidate| {
                candidate.get("outerInvocationId").and_then(Value::as_str)
                    == Some(outer_invocation_id.as_str())
                    && candidate.get("turn").and_then(Value::as_u64) == Some(u64::from(turn))
            })
        {
            return if existing == value {
                Ok(())
            } else {
                Err(WorkflowPipelineError::Store(
                    "model/tool exchange identity was reused with changed provider context".into(),
                ))
            };
        }
        self.append("pipeline.model-tool-exchange", &key, value)
    }

    /// Appends one immutable todo-list snapshot for the Run. Later snapshots
    /// supersede earlier ones; the latest event for a Run is the live list.
    fn record_todo_state(
        &self,
        run_id: &StableId,
        todos: &Value,
    ) -> Result<(), WorkflowPipelineError> {
        let key = digest_id(
            "record.todo-state",
            &format!("{}:{}", run_id.as_str(), canonical_hash(todos)?),
        )?;
        self.append(
            "pipeline.todo-state",
            &key,
            json!({"schemaVersion": 1, "runId": run_id, "todos": todos}),
        )
    }

    /// Records one user answer to a question, keyed by the durable question
    /// identity. Recording before the resume is what makes the answer
    /// deliverable exactly once: a replayed resume re-reads the same value.
    pub(crate) fn record_question_answer(
        &self,
        question_id: &str,
        answer: &Value,
    ) -> Result<(), WorkflowPipelineError> {
        let key = digest_id("record.question-answer", question_id)?;
        self.append(
            "pipeline.question-answer",
            &key,
            json!({"schemaVersion": 1, "questionId": question_id, "answer": answer}),
        )
    }

    /// The recorded answer to one question, if the user has answered it.
    pub(crate) fn question_answer(
        &self,
        question_id: &str,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        Ok(self
            .events("pipeline.question-answer")?
            .into_iter()
            .filter(|value| value.get("questionId").and_then(Value::as_str) == Some(question_id))
            .last()
            .and_then(|value| value.get("answer").cloned()))
    }

    /// Latest immutable todo-list snapshot for the Run; the newest recorded
    /// event is the live task list shown in the UI.
    pub(crate) fn todo_state(
        &self,
        run_id: &StableId,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        Ok(self
            .events("pipeline.todo-state")?
            .into_iter()
            .filter(|value| value.get("runId").and_then(Value::as_str) == Some(run_id.as_str()))
            .last()
            .and_then(|value| value.get("todos").cloned()))
    }

    /// Distinct files this Run has read or changed, oldest observation first,
    /// most recent [`TOUCHED_FILE_LIMIT`] kept. Only content-bearing file tools
    /// count; a listing or a search resolves no file the model has seen. Each
    /// file is named the way the tool call named it, because a resolved path is
    /// relative to the reviewed directory scope and means nothing on its own.
    pub(crate) fn touched_files(
        &self,
        run_id: &StableId,
    ) -> Result<Vec<String>, WorkflowPipelineError> {
        let mut files: Vec<String> = Vec::new();
        for record in self.events("pipeline.tool-outcome")? {
            if record.get("runId").and_then(Value::as_str) != Some(run_id.as_str())
                || record.get("isError").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let capability = record
                .get("capabilityId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !matches!(
                capability,
                FILE_READ_CAPABILITY_ID | FILE_EDIT_CAPABILITY_ID | FILE_WRITE_CAPABILITY_ID
            ) {
                continue;
            }
            let Some(path) = record
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| record.get("resolvedPath").and_then(Value::as_str))
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            if !files.iter().any(|seen| seen == path) {
                files.push(path.to_owned());
            }
        }
        if files.len() > TOUCHED_FILE_LIMIT {
            files.drain(..files.len() - TOUCHED_FILE_LIMIT);
        }
        Ok(files)
    }

    /// Appends one immutable goal snapshot for the Run. Later snapshots
    /// supersede earlier ones; the newest event for a Run is the live goal,
    /// which is how the goal survives a Wait resume and crash recovery without
    /// replaying the tool call.
    fn record_goal_state(
        &self,
        run_id: &StableId,
        goal: &Value,
    ) -> Result<(), WorkflowPipelineError> {
        let key = digest_id(
            "record.goal-state",
            &format!("{}:{}", run_id.as_str(), canonical_hash(goal)?),
        )?;
        self.append(
            "pipeline.goal-state",
            &key,
            json!({"schemaVersion": 1, "runId": run_id, "goal": goal}),
        )
    }

    /// Latest recorded goal snapshot for the Run, including a cleared state.
    /// Callers use `goal::is_live` to decide whether an objective is in effect.
    pub(crate) fn goal_state(
        &self,
        run_id: &StableId,
    ) -> Result<Option<Value>, WorkflowPipelineError> {
        Ok(self
            .events("pipeline.goal-state")?
            .into_iter()
            .filter(|value| value.get("runId").and_then(Value::as_str) == Some(run_id.as_str()))
            .last()
            .and_then(|value| value.get("goal").cloned()))
    }

    fn invocation(
        &self,
        proposal_id: &StableId,
    ) -> Result<Option<ToolInvocationRecordV1>, WorkflowPipelineError> {
        self.events_matching("pipeline.tool-invocation-prepared", |record| {
            record
                .pointer("/proposal/proposal_id")
                .and_then(Value::as_str)
                == Some(proposal_id.as_str())
        })?
        .into_iter()
        .map(|value| serde_json::from_value(value).map_err(json_error))
        .collect::<Result<Vec<ToolInvocationRecordV1>, _>>()
        .map(|records| {
            records
                .into_iter()
                .find(|record| &record.proposal.proposal_id == proposal_id)
        })
    }

    fn invocation_for_dispatch(
        &self,
        dispatch: &ApprovedDispatchV1,
    ) -> Result<Option<ToolInvocationRecordV1>, WorkflowPipelineError> {
        self.invocation(&dispatch.proposal_id)
    }

    fn outcome(
        &self,
        invocation_id: &StableId,
    ) -> Result<Option<ToolOutcomeRecordV1>, WorkflowPipelineError> {
        self.events_matching("pipeline.tool-outcome", |record| {
            record["invocationId"] == invocation_id.as_str()
        })?
        .into_iter()
        .map(|value| serde_json::from_value(value).map_err(json_error))
        .collect::<Result<Vec<ToolOutcomeRecordV1>, _>>()
        .map(|records| {
            records
                .into_iter()
                .find(|record| &record.invocation_id == invocation_id)
        })
    }

    fn events(&self, kind: &str) -> Result<Vec<Value>, WorkflowPipelineError> {
        self.events_matching(kind, |_| true)
    }

    /// The most recent content this Run durably observed for one file, newest
    /// first. Only settled file outcomes carry a content hash; a read, edit or
    /// write therefore all count as an observation.
    fn file_observation(
        &self,
        run_id: &StableId,
        path: &str,
    ) -> Result<Option<FileObservationV1>, WorkflowPipelineError> {
        let mut observations = self
            .cache
            .recent(
                &self.store,
                TOOL_RECORD_CHAT_ID,
                STORE_BRANCH_ID,
                "pipeline.tool-outcome",
                1,
                |event| {
                    let record = event.payload.get("record")?;
                    if record["runId"] != run_id.as_str() {
                        return None;
                    }
                    let recorded = record
                        .get("resolvedPath")
                        .and_then(Value::as_str)
                        .or_else(|| record.get("path").and_then(Value::as_str))?;
                    if recorded != path {
                        return None;
                    }
                    let content_hash = record["result"]["contentHash"].as_str()?;
                    Some(FileObservationV1 {
                        content_hash: content_hash.to_owned(),
                        bytes: record["result"]["bytes"]
                            .as_u64()
                            .or_else(|| record["result"]["bytesWritten"].as_u64()),
                    })
                },
            )
            .map_err(WorkflowPipelineError::Store)?;
        Ok(observations.pop())
    }

    /// Borrow the cached kind index and clone only selected records.
    fn events_matching(
        &self,
        kind: &str,
        predicate: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Value>, WorkflowPipelineError> {
        self.cache
            .select(
                &self.store,
                TOOL_RECORD_CHAT_ID,
                STORE_BRANCH_ID,
                Some(kind),
                |event| {
                    event
                        .payload
                        .get("record")
                        .filter(|record| predicate(record))
                        .cloned()
                },
            )
            .map_err(WorkflowPipelineError::Store)
    }

    fn append(
        &self,
        kind: &str,
        key: &StableId,
        record: Value,
    ) -> Result<(), WorkflowPipelineError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| WorkflowPipelineError::Store("tool record lock poisoned".into()))?;
        let expected_head = self
            .store
            .head_sequence(TOOL_RECORD_CHAT_ID, STORE_BRANCH_ID)
            .map_err(local_store_error)?
            .unwrap_or(0);
        self.store
            .commit(&CommitBatch {
                chat_id: TOOL_RECORD_CHAT_ID.into(),
                branch_id: STORE_BRANCH_ID.into(),
                expected_head,
                events: vec![Event {
                    event_id: digest_id(
                        "record.tool-event",
                        &format!("{kind}:{}", canonical_hash(&record)?),
                    )?
                    .to_string(),
                    kind: kind.into(),
                    payload: json!({"schemaVersion":1,"record":record}),
                }],
                attempt: None,
                checkpoint: None,
                deduplication: Some(Deduplication {
                    key_type: kind.into(),
                    key: key.to_string(),
                    request_hash: String::new(),
                }),
                outbox: Vec::new(),
            })
            .map_err(local_store_error)?;
        Ok(())
    }
}

struct CommittedToolResultAckV1;

impl CommittedWorkerResultPortV1 for CommittedToolResultAckV1 {
    fn deliver(&self, _result: &WorkerResultOutboxV1) -> Result<DeliveryAcceptanceV1, BrokerError> {
        Ok(DeliveryAcceptanceV1::Accepted)
    }
}

fn legacy_manifest(manifest: &AuthorityManifestV1) -> AuthorityManifest {
    AuthorityManifest {
        manifest_id: manifest.manifest_id.clone(),
        capability_bindings: manifest
            .capability_bindings
            .iter()
            .map(|binding| CapabilityBinding {
                capability_id: binding.capability_id.clone(),
                adapter_version: binding.adapter_version.clone(),
                enabled: binding.enabled,
                compatible: binding.compatible,
                approval: binding.approval,
            })
            .collect(),
        summary: manifest.summary.clone(),
    }
}

fn validate_call_arguments(
    binding: &StoredFileToolBindingV1,
    arguments: &Value,
) -> Result<(), WorkflowPipelineError> {
    if let StoredFileToolLimitV1::Job { operation } = &binding.limit {
        return jobs::validate(operation, arguments);
    }
    let object = arguments
        .as_object()
        .ok_or_else(|| invalid_tool("tool arguments must be an object"))?;
    let expected_keys: BTreeSet<&str> = match &binding.limit {
        StoredFileToolLimitV1::Context { .. } => {
            aworkit_capability_host::context_compression::retrieval::Request::parse(arguments)
                .map_err(|e| invalid_tool(&e))?;
            return Ok(());
        }
        StoredFileToolLimitV1::WorkspaceInstructions { .. } => {
            return Err(invalid_tool(
                "automatic context plugins cannot be called as tools",
            ));
        }
        StoredFileToolLimitV1::Skill { .. } => BTreeSet::from(["name"]),
        StoredFileToolLimitV1::ImageRead | StoredFileToolLimitV1::LocalImageRead => {
            BTreeSet::from(["path"])
        }
        StoredFileToolLimitV1::Read { .. } => BTreeSet::from(["limit", "offset", "path"]),
        StoredFileToolLimitV1::Screenshot => BTreeSet::from(["operation", "target"]),
        StoredFileToolLimitV1::Search { .. } => BTreeSet::from(["path", "query"]),
        StoredFileToolLimitV1::List { .. } | StoredFileToolLimitV1::Grep { .. }
            if binding.file_access_version.is_some() =>
        {
            BTreeSet::from(["pattern", "path"])
        }
        StoredFileToolLimitV1::List { .. } | StoredFileToolLimitV1::Grep { .. } => {
            BTreeSet::from(["pattern"])
        }
        StoredFileToolLimitV1::Edit { .. } => BTreeSet::from(["path", "old_string", "new_string"]),
        StoredFileToolLimitV1::Write { .. } => BTreeSet::from(["path", "content"]),
        StoredFileToolLimitV1::Shell { .. } => BTreeSet::from(["command"]),
        StoredFileToolLimitV1::Job { .. } => unreachable!("validated above"),
        StoredFileToolLimitV1::Python { .. } => BTreeSet::from(["script"]),
        StoredFileToolLimitV1::Todo => BTreeSet::from(["todos"]),
        StoredFileToolLimitV1::AskUser => BTreeSet::from([
            "prompt",
            "options",
            "allowFreeText",
            "defaultOptionId",
            "title",
        ]),
        StoredFileToolLimitV1::Browse => BTreeSet::from(["prompt", "kind", "title"]),
        StoredFileToolLimitV1::Goal => BTreeSet::from(["operation", "goal", "note"]),
        StoredFileToolLimitV1::WebSearch { .. } => BTreeSet::from(["query", "limit", "freshness"]),
        StoredFileToolLimitV1::TelegramNotify { .. } => BTreeSet::from(["message", "severity"]),
        StoredFileToolLimitV1::WebFetch { .. }
            if binding.capability_id == WEB_EXTRACT_CAPABILITY_ID =>
        {
            BTreeSet::from(["urls", "char_limit", "documentId", "offset", "feedContent"])
        }
        StoredFileToolLimitV1::WebFetch { .. } => {
            BTreeSet::from(["url", "documentId", "offset", "feedContent"])
        }
        StoredFileToolLimitV1::ExternalAgent { .. } => {
            BTreeSet::from(["task", "model", "reasoningEffort", "runInBackground"])
        }
        StoredFileToolLimitV1::Subagent {
            inherit_parent_tools: true,
            ..
        } => BTreeSet::from(["task", "context", "readOnly", "runInBackground"]),
        StoredFileToolLimitV1::Subagent { .. } => BTreeSet::from(["task", "context"]),
        StoredFileToolLimitV1::SubagentFork { .. } => {
            BTreeSet::from(["task", "context", "readOnly", "runInBackground"])
        }
        StoredFileToolLimitV1::SubagentControl { operation, .. } => match operation.as_str() {
            "list" => BTreeSet::new(),
            "message" => BTreeSet::from(["childId", "message", "runInBackground"]),
            "cancel" => BTreeSet::from(["childId"]),
            _ => return Err(invalid_tool("unknown subagent control operation")),
        },
        // A workflow tool's frozen parameter names are the exact inputs it
        // exposes; validate_comfyui_arguments enforces the required ones.
        StoredFileToolLimitV1::ComfyUi { parameters, .. } => parameters
            .iter()
            .filter_map(|parameter| parameter.get("name").and_then(Value::as_str))
            .collect::<BTreeSet<_>>(),
        StoredFileToolLimitV1::ComfyUiAuthoring { .. } => match binding.capability_id.as_str() {
            crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID => {
                BTreeSet::from(["limit", "search"])
            }
            crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID => {
                BTreeSet::from(["free_memory", "unload_models"])
            }
            _ => BTreeSet::from(["workflow"]),
        },
        // MCP argument shapes are server-defined; the frozen validator only
        // bounds the payload. The session layer enforces the exact discovered
        // schema hash before the peer sees the call.
        StoredFileToolLimitV1::Mcp { .. } => return validate_mcp_arguments(arguments),
    };
    let observed_keys = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
    let valid_keys = match &binding.limit {
        StoredFileToolLimitV1::List { .. } | StoredFileToolLimitV1::Grep { .. }
            if binding.file_access_version.is_some() =>
        {
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("pattern")
        }
        StoredFileToolLimitV1::Screenshot => {
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("operation")
        }
        StoredFileToolLimitV1::Subagent { .. } | StoredFileToolLimitV1::SubagentFork { .. } => {
            if object.get("readOnly").is_some_and(|v| !v.is_boolean()) {
                return Err(invalid_tool("readOnly must be boolean"));
            }
            if object
                .get("runInBackground")
                .is_some_and(|v| !v.is_boolean())
            {
                return Err(invalid_tool("runInBackground must be boolean"));
            }
            // The subagent context slice is optional; the task is required.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("task")
        }
        StoredFileToolLimitV1::SubagentControl { operation, .. } => match operation.as_str() {
            // The background override is optional; the childId and message are not.
            "message" => {
                observed_keys.is_subset(&expected_keys)
                    && observed_keys.contains("childId")
                    && observed_keys.contains("message")
            }
            _ => observed_keys == expected_keys,
        },
        StoredFileToolLimitV1::WebSearch { .. } => {
            // Hermes exposes `limit` as an optional call-level request. The
            // frozen Settings maximum remains the hard authority ceiling.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("query")
        }
        StoredFileToolLimitV1::TelegramNotify { .. } => {
            // The text is required; the severity label is optional and defaults
            // to info. The recipient is never an argument.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("message")
        }
        StoredFileToolLimitV1::Read { .. } => {
            // `offset` and `limit` page a large file; the path is required and
            // both paging parameters are optional.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("path")
        }
        StoredFileToolLimitV1::Goal => {
            // The operation is required; the objective and note are optional
            // because complete and clear need neither.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("operation")
        }
        StoredFileToolLimitV1::AskUser => {
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("prompt")
        }
        StoredFileToolLimitV1::Browse => {
            observed_keys.is_subset(&expected_keys)
                && observed_keys.contains("prompt")
                && observed_keys.contains("kind")
        }
        StoredFileToolLimitV1::WebFetch { .. }
            if binding.capability_id == WEB_EXTRACT_CAPABILITY_ID =>
        {
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("urls")
        }
        StoredFileToolLimitV1::WebFetch { .. } => {
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("url")
        }
        StoredFileToolLimitV1::ExternalAgent { .. } => {
            // The task is required; the model route overrides are optional.
            observed_keys.is_subset(&expected_keys) && observed_keys.contains("task")
        }
        // Workflow parameters are optional unless frozen as required, and the
        // authoring helpers take an optional search and limit; the typed
        // validators below enforce every required argument.
        StoredFileToolLimitV1::ComfyUi { .. } | StoredFileToolLimitV1::ComfyUiAuthoring { .. } => {
            observed_keys.is_subset(&expected_keys)
        }
        _ => observed_keys == expected_keys,
    };
    if !valid_keys {
        let observed = observed_keys.into_iter().collect::<Vec<_>>().join(", ");
        let expected = expected_keys.into_iter().collect::<Vec<_>>().join(", ");
        return Err(invalid_tool(&format!(
            "tool arguments contain missing or unknown fields (received: [{observed}]; expected: [{expected}])"
        )));
    }
    if let Some(path) = object.get("path").and_then(Value::as_str) {
        if path.is_empty()
            || path.len() > 4096
            || path.contains('\0')
            || (Path::new(path).is_absolute()
                && binding.file_access_version.is_none()
                && !matches!(binding.limit, StoredFileToolLimitV1::LocalImageRead))
        {
            return Err(invalid_tool(
                if binding.file_access_version.is_some()
                    || matches!(binding.limit, StoredFileToolLimitV1::LocalImageRead)
                {
                    "file path must be non-empty, at most 4096 bytes, and contain no NUL; use an absolute path or a relative Chat workspace path"
                } else {
                    "tool path must be a bounded relative path inside the frozen project root"
                },
            ));
        }
    }
    match &binding.limit {
        StoredFileToolLimitV1::Job { .. } => unreachable!("validated above"),
        StoredFileToolLimitV1::ImageRead | StoredFileToolLimitV1::LocalImageRead => {
            if object.get("path").and_then(Value::as_str).is_none() {
                return Err(invalid_tool("image path must be text"));
            }
        }
        StoredFileToolLimitV1::Screenshot => {
            match object.get("operation").and_then(Value::as_str) {
                Some("list") if !object.contains_key("target") => {}
                Some("capture")
                    if object
                        .get("target")
                        .and_then(Value::as_str)
                        .is_some_and(|s| {
                            !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
                        }) => {}
                _ => {
                    return Err(invalid_tool(
                        "use operation=list, or operation=capture with a listed target",
                    ));
                }
            }
        }
        StoredFileToolLimitV1::Context { .. } => {}
        StoredFileToolLimitV1::WorkspaceInstructions { .. } => {
            return Err(invalid_tool(
                "automatic context plugins cannot be called as tools",
            ));
        }
        StoredFileToolLimitV1::Skill { .. } => {
            object
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_tool("skill name must be a string"))?;
        }
        StoredFileToolLimitV1::Search { .. } => {
            object
                .get("query")
                .and_then(Value::as_str)
                .filter(|query| {
                    !query.is_empty()
                        && query.len() <= MAXIMUM_FILE_SEARCH_QUERY_BYTES
                        && !query.contains('\0')
                })
                .ok_or_else(|| invalid_tool("search query is empty, oversized, or malformed"))?;
        }
        StoredFileToolLimitV1::List { .. } => {
            object
                .get("pattern")
                .and_then(Value::as_str)
                .filter(|pattern| !pattern.is_empty() && pattern.len() <= 4096)
                .ok_or_else(|| invalid_tool("glob pattern is empty or oversized"))?;
        }
        StoredFileToolLimitV1::Grep { .. } => {
            object
                .get("pattern")
                .and_then(Value::as_str)
                .filter(|pattern| !pattern.is_empty() && pattern.len() <= 16_384)
                .ok_or_else(|| invalid_tool("regex pattern is empty or oversized"))?;
        }
        StoredFileToolLimitV1::Edit { .. } => {
            for field in ["old_string", "new_string"] {
                object
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|value| {
                        value.len() <= MAXIMUM_TOOL_PAYLOAD_BYTES && !value.contains('\0')
                    })
                    .ok_or_else(|| {
                        invalid_tool("edit strings are empty, oversized, or malformed")
                    })?;
            }
        }
        StoredFileToolLimitV1::Write { .. } => {
            object
                .get("content")
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 1024 * 1024 && !value.contains('\0'))
                .ok_or_else(|| invalid_tool("file content is empty, oversized, or malformed"))?;
        }
        StoredFileToolLimitV1::Shell { .. } => {
            object
                .get("command")
                .and_then(Value::as_str)
                .filter(|value| {
                    !value.is_empty() && value.len() <= 256 * 1024 && !value.contains('\0')
                })
                .ok_or_else(|| invalid_tool("shell command is empty, oversized, or malformed"))?;
        }
        StoredFileToolLimitV1::Python { .. } => {
            object
                .get("script")
                .and_then(Value::as_str)
                .filter(|value| {
                    !value.is_empty() && value.len() <= 256 * 1024 && !value.contains('\0')
                })
                .ok_or_else(|| invalid_tool("python script is empty, oversized, or malformed"))?;
        }
        StoredFileToolLimitV1::Todo => {
            let todos = object
                .get("todos")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid_tool("todo list must be an array"))?;
            if todos.len() > 64 {
                return Err(invalid_tool("todo list exceeds 64 items"));
            }
            for todo in todos {
                let todo = todo
                    .as_object()
                    .ok_or_else(|| invalid_tool("todo items must be objects"))?;
                let content = todo
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty() && value.len() <= 4096)
                    .ok_or_else(|| invalid_tool("todo content is empty or oversized"))?;
                if !matches!(
                    todo.get("status").and_then(Value::as_str),
                    Some("pending" | "in_progress" | "completed")
                ) {
                    return Err(invalid_tool(
                        "todo status must be pending, in_progress, or completed",
                    ));
                }
                let keys = todo.keys().map(String::as_str).collect::<BTreeSet<_>>();
                if keys != BTreeSet::from(["content", "status"]) {
                    return Err(invalid_tool("todo items accept exactly content and status"));
                }
                let _ = content;
            }
        }
        StoredFileToolLimitV1::Goal => goal::validate(object)?,
        StoredFileToolLimitV1::AskUser => question::validate_ask_user(object)?,
        StoredFileToolLimitV1::Browse => question::validate_browse(object)?,
        StoredFileToolLimitV1::WebSearch { .. } => {
            object
                .get("query")
                .and_then(Value::as_str)
                .filter(|query| !query.is_empty() && query.len() <= 16_384 && !query.contains('\0'))
                .ok_or_else(|| {
                    invalid_tool("web search query is empty, oversized, or malformed")
                })?;
            if object
                .get("limit")
                .is_some_and(|limit| !matches!(limit.as_u64(), Some(1..=100)))
            {
                return Err(invalid_tool(
                    "web search limit must be an integer from 1 through 100",
                ));
            }
            if object.get("freshness").is_some_and(|freshness| {
                !matches!(freshness.as_str(), Some("auto" | "current" | "any"))
            }) {
                return Err(invalid_tool(
                    "web search freshness must be auto, current, or any",
                ));
            }
        }
        StoredFileToolLimitV1::WebFetch { .. } => {
            web::validate_continuation(arguments)?;
            if binding.capability_id == WEB_EXTRACT_CAPABILITY_ID {
                let urls = object
                    .get("urls")
                    .and_then(Value::as_array)
                    .filter(|urls| !urls.is_empty() && urls.len() <= 10)
                    .ok_or_else(|| invalid_tool("web extract requires from 1 through 10 URLs"))?;
                if urls.iter().any(|url| {
                    url.as_str()
                        .is_none_or(|url| url.is_empty() || url.len() > 4096 || url.contains('\0'))
                }) {
                    return Err(invalid_tool("web extract URLs are empty or oversized"));
                }
                if object.get("char_limit").is_some_and(|limit| {
                    !matches!(limit.as_u64(), Some(1..=WEB_FETCH_MAXIMUM_EXTRACT_BYTES_V1))
                }) {
                    return Err(invalid_tool(
                        "web extract char_limit exceeds the native extraction bound",
                    ));
                }
            } else {
                object
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty() && url.len() <= 4096)
                    .ok_or_else(|| invalid_tool("web fetch url is empty or oversized"))?;
            }
        }
        StoredFileToolLimitV1::TelegramNotify { .. } => {
            telegram_notify_text(arguments).map_err(|error| invalid_tool(&error))?;
        }
        StoredFileToolLimitV1::ExternalAgent { .. } => {
            object
                .get("task")
                .and_then(Value::as_str)
                .filter(|task| {
                    !task.is_empty()
                        && task.len() <= SUBAGENT_MAXIMUM_TASK_BYTES
                        && !task.contains('\0')
                })
                .ok_or_else(|| {
                    invalid_tool("external delegation task is empty, oversized, or malformed")
                })?;
            // A caller may narrow the frozen route, never widen it: the values
            // are still gated against the backend that will run them.
            if object.get("model").is_some_and(|model| {
                model
                    .as_str()
                    .is_none_or(|model| model.trim().is_empty() || model.len() > 256)
            }) {
                return Err(invalid_tool("external delegation model is malformed"));
            }
            if object.get("reasoningEffort").is_some_and(|effort| {
                effort.as_str().is_none_or(|effort| {
                    !super::settings_v2::EXTERNAL_AGENT_REASONING_EFFORTS.contains(&effort)
                })
            }) {
                return Err(invalid_tool(
                    "external delegation reasoning effort is not a known effort",
                ));
            }
            if object
                .get("runInBackground")
                .is_some_and(|value| !value.is_boolean())
            {
                return Err(invalid_tool(
                    "external delegation runInBackground must be boolean",
                ));
            }
        }
        StoredFileToolLimitV1::Subagent { .. } | StoredFileToolLimitV1::SubagentFork { .. } => {
            object
                .get("task")
                .and_then(Value::as_str)
                .filter(|task| {
                    !task.is_empty()
                        && task.len() <= SUBAGENT_MAXIMUM_TASK_BYTES
                        && !task.contains('\0')
                })
                .ok_or_else(|| invalid_tool("subagent task is empty, oversized, or malformed"))?;
            if let Some(context) = object.get("context") {
                context
                    .as_str()
                    .filter(|context| {
                        context.len() <= SUBAGENT_MAXIMUM_CONTEXT_BYTES && !context.contains('\0')
                    })
                    .ok_or_else(|| invalid_tool("subagent context is oversized or malformed"))?;
            }
        }
        StoredFileToolLimitV1::SubagentControl { operation, .. } => {
            subagent::validate_control(operation.as_str(), arguments)?;
        }
        StoredFileToolLimitV1::Read { .. } => {
            if object
                .get("offset")
                .is_some_and(|value| value.as_u64().is_none_or(|offset| offset < 1))
            {
                return Err(invalid_tool("read offset must be an integer of at least 1"));
            }
            if object
                .get("limit")
                .is_some_and(|value| value.as_u64().is_none_or(|limit| limit < 1))
            {
                return Err(invalid_tool("read limit must be an integer of at least 1"));
            }
        }
        // MCP argument payloads were bounded in the shape check above; the
        // server schema is enforced by the session layer at call time.
        StoredFileToolLimitV1::ComfyUi { parameters, .. } => {
            validate_comfyui_arguments(parameters, object)?;
        }
        StoredFileToolLimitV1::ComfyUiAuthoring { .. } => {
            validate_comfyui_authoring_arguments(&binding.capability_id, object)?;
        }
        StoredFileToolLimitV1::Mcp { .. } => {}
    }
    Ok(())
}

/// Bounds an MCP call's arguments without imposing the server schema, which
/// the session layer enforces through the pinned discovery hash.
fn validate_mcp_arguments(arguments: &Value) -> Result<(), WorkflowPipelineError> {
    let object = arguments
        .as_object()
        .ok_or_else(|| invalid_tool("MCP tool arguments must be an object"))?;
    if serde_json::to_vec(object).map_or(true, |bytes| bytes.len() > MAXIMUM_TOOL_PAYLOAD_BYTES) {
        return Err(invalid_tool(
            "MCP tool arguments exceed the 256 KiB payload bound",
        ));
    }
    if object.values().any(Value::is_null) {
        return Err(invalid_tool("MCP tool arguments must not contain null"));
    }
    Ok(())
}

/// Validates one ComfyUI call against the parameter bindings frozen with it.
///
/// The frozen bindings are the exact inputs the workflow exposes, so an
/// undeclared key, a missing required value, a null, a wrong JSON type or a
/// value outside a reported choice set is refused before ComfyUI sees it.
fn validate_comfyui_arguments(
    parameters: &[Value],
    object: &serde_json::Map<String, Value>,
) -> Result<(), WorkflowPipelineError> {
    let mut known = BTreeSet::new();
    for parameter in parameters {
        let name = parameter
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_tool("ComfyUI parameter binding is missing its name"))?;
        known.insert(name.to_owned());
    }
    if let Some(unknown) = object.keys().find(|key| !known.contains(*key)) {
        return Err(invalid_tool(&format!(
            "ComfyUI tool does not accept the argument '{unknown}'"
        )));
    }
    for parameter in parameters {
        let name = parameter
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let required = parameter
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(value) = object.get(name) else {
            if required {
                return Err(invalid_tool(&format!(
                    "ComfyUI tool requires the argument '{name}'"
                )));
            }
            continue;
        };
        if value.is_null() {
            return Err(invalid_tool(&format!(
                "ComfyUI argument '{name}' must not be null"
            )));
        }
        let kind = parameter
            .get("valueKind")
            .and_then(Value::as_str)
            .unwrap_or("string");
        let matches_kind = match kind {
            "string" | "upload_image" => value.is_string(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            _ => false,
        };
        if !matches_kind {
            return Err(invalid_tool(&format!(
                "ComfyUI argument '{name}' must be a {kind}"
            )));
        }
        let choices = parameter.get("choices").and_then(Value::as_array);
        if let Some(choices) = choices {
            if !choices.is_empty() && !choices.contains(value) {
                return Err(invalid_tool(&format!(
                    "ComfyUI argument '{name}' is not one of the workflow's allowed values"
                )));
            }
        }
    }
    Ok(())
}

/// Validates one ComfyUI authoring call against the helper's frozen shape.
///
/// The two helpers are read-only, so the call has no side effect to bound; the
/// validator still refuses a malformed search, an out-of-range limit and a
/// missing or oversized workflow id before the server or the filesystem sees
/// the call.
fn validate_comfyui_authoring_arguments(
    capability_id: &str,
    object: &serde_json::Map<String, Value>,
) -> Result<(), WorkflowPipelineError> {
    match capability_id {
        crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID => {
            if object
                .get("search")
                .is_some_and(|value| value.as_str().is_none_or(|search| search.len() > 4_096))
            {
                return Err(invalid_tool(
                    "ComfyUI node search must be a string of at most 4096 bytes",
                ));
            }
            if object.get("limit").is_some_and(|value| {
                value
                    .as_u64()
                    .is_none_or(|limit| !(1..=200).contains(&limit))
            }) {
                return Err(invalid_tool(
                    "ComfyUI node limit must be an integer from 1 through 200",
                ));
            }
        }
        crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID => {
            // The id is optional: omitting it lists the configured tools.
            if let Some(workflow) = object.get("workflow") {
                workflow
                    .as_str()
                    .filter(|value| {
                        !value.is_empty() && value.len() <= 128 && !value.contains('\0')
                    })
                    .ok_or_else(|| invalid_tool("ComfyUI workflow id must be a bounded string"))?;
            }
        }
        crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID => {
            for flag in ["unload_models", "free_memory"] {
                if object.get(flag).is_some_and(|value| !value.is_boolean()) {
                    return Err(invalid_tool(&format!(
                        "ComfyUI free-memory {flag} must be a boolean"
                    )));
                }
            }
        }
        _ => return Err(invalid_tool("unknown ComfyUI authoring capability")),
    }
    Ok(())
}

fn exact_unsigned_configuration(
    configuration: &Value,
    fixed: &[(&str, Value)],
    numeric_name: &str,
    minimum: u64,
    maximum: u64,
) -> Result<usize, WorkflowPipelineError> {
    Ok(
        *freeze_configuration(configuration, fixed, &[(numeric_name, minimum, maximum)])?
            .get(numeric_name)
            .expect("frozen numeric field"),
    )
}

fn freeze_web_search_configuration(
    requested: &WorkflowToolBindingV1,
) -> Result<WebSearchConfigurationV1, WorkflowPipelineError> {
    let configuration =
        serde_json::from_value::<WebSearchConfigurationV1>(requested.configuration.clone())
            .map_err(|_| invalid_tool("web-search configuration does not match adapter v2"))?;
    configuration
        .validate()
        .map_err(|error| invalid_tool(&error.to_string()))?;
    Ok(configuration)
}

/// A Telegram chat id is a signed decimal integer. Bounding its shape here keeps
/// a malformed Settings value from ever reaching the Bot API path.
fn valid_telegram_chat_id(chat_id: &str) -> bool {
    let digits = chat_id.strip_prefix('-').unwrap_or(chat_id);
    !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Reads the one authority-bearing value of a frozen notification binding.
///
/// The chat id is frozen into the tool configuration at freeze time and is the
/// only recipient this capability can ever address; the model's arguments never
/// contribute to it.
fn freeze_telegram_notify_chat_id(configuration: &Value) -> Result<String, WorkflowPipelineError> {
    let object = configuration
        .as_object()
        .ok_or_else(|| invalid_tool("Telegram notification configuration must be an object"))?;
    // An empty configuration means the tool exists in Settings but no bot is
    // paired yet. It freezes as an unconfigured capability whose call refuses
    // with the setting to fix, instead of making the whole workflow unusable.
    if object.is_empty() {
        return Ok(String::new());
    }
    if object.len() != 1 {
        return Err(invalid_tool(
            "Telegram notification configuration accepts exactly the paired notification chat id",
        ));
    }
    let chat_id = object
        .get("chatId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|chat_id| valid_telegram_chat_id(chat_id))
        .ok_or_else(|| {
            invalid_tool(
                "Telegram notification requires the numeric notification chat paired in Settings → Telegram",
            )
        })?;
    Ok(chat_id.to_owned())
}

/// Freezes the system bot's recipient and token binding into the notify tool's
/// Settings snapshot.
///
/// This is the one place the contract is checked, so a disabled, unpaired or
/// tokenless Telegram refuses the tool with the exact Settings name to fix
/// instead of offering a capability that cannot deliver. The secret itself is
/// never copied here: the binding is only a reference, and the token is
/// materialized per invocation through the credential vault.
pub(crate) fn freeze_telegram_notify_settings(
    tool: &mut super::settings_v2::BuiltInToolConfigurationV2,
    telegram: &super::settings_v2::TelegramConfigurationV2,
) -> Result<(), String> {
    if !telegram.enabled {
        return Err(
            "Telegram is disabled; enable it in Settings → Telegram and pair your account".into(),
        );
    }
    let credential_ref = telegram
        .credential_ref
        .as_deref()
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
        .ok_or_else(|| "Telegram has no bot token; store one in Settings → Telegram".to_owned())?;
    let paired = telegram
        .paired_user_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|user| !user.is_empty());
    if !paired {
        return Err(
            "Telegram is not paired; pair your Telegram account in Settings → Telegram".into(),
        );
    }
    let chat_id = telegram
        .notification_chat_id
        .as_deref()
        .map(str::trim)
        .filter(|chat_id| valid_telegram_chat_id(chat_id))
        .ok_or_else(|| {
            "Telegram has no notification chat; pair your Telegram account in Settings → Telegram"
                .to_owned()
        })?;
    tool.configuration
        .insert("chatId".into(), Value::String(chat_id.to_owned()));
    tool.credential_bindings = vec![super::settings_v2::NamedCredentialBindingV2 {
        name: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned(),
        credential_ref: credential_ref.to_owned(),
        field: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned(),
    }];
    Ok(())
}

/// Builds the exact text one notification call sends.
///
/// Validation and dispatch share this function, so the bound the model is
/// refused on is exactly the bound that would be sent: a message that leaves an
/// urgent prefix no room is a recoverable tool error, never a silent truncation.
fn telegram_notify_text(arguments: &Value) -> Result<String, String> {
    let message = arguments
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "telegram message must be text".to_owned())?;
    let characters = message.chars().count();
    if characters == 0
        || characters > MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS
        || message.trim().is_empty()
        || message.contains('\0')
    {
        return Err(format!(
            "telegram message must be from 1 through {MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS} characters of text"
        ));
    }
    let urgent = match arguments.get("severity") {
        None => false,
        Some(Value::String(severity)) if severity == "info" || severity == "warning" => false,
        Some(Value::String(severity)) if severity == "urgent" => true,
        Some(_) => return Err("telegram severity must be info, warning, or urgent".to_owned()),
    };
    let text = if urgent {
        format!("⚠️ {message}")
    } else {
        message.to_owned()
    };
    if telegram_utf16_len(&text) > MAX_MESSAGE_UNITS {
        return Err(format!(
            "telegram message exceeds the {MAX_MESSAGE_UNITS} character message limit once the urgent marker is added; shorten it"
        ));
    }
    Ok(text)
}

fn freeze_tool_secret(
    requested: &WorkflowToolBindingV1,
    limit: &StoredFileToolLimitV1,
) -> Result<Option<StoredToolSecretBindingV1>, WorkflowPipelineError> {
    // An unconfigured Telegram notifier has no recipient to protect and no
    // token to lease; its call refuses until Settings pairs a bot.
    if matches!(limit, StoredFileToolLimitV1::TelegramNotify { chat_id } if chat_id.is_empty()) {
        return Ok(None);
    }
    let accepts_secret = matches!(
        limit,
        StoredFileToolLimitV1::WebSearch { .. } | StoredFileToolLimitV1::TelegramNotify { .. }
    );
    if !accepts_secret && !requested.credential_bindings.is_empty() {
        return Err(invalid_tool(
            "the selected built-in adapter does not accept credential bindings",
        ));
    }
    if requested.credential_bindings.len() > 1 {
        return Err(invalid_tool(
            "the selected built-in adapter accepts at most one credential binding",
        ));
    }
    let Some(binding) = requested.credential_bindings.first() else {
        if matches!(limit, StoredFileToolLimitV1::WebSearch { configuration } if web_search_requires_key(configuration))
        {
            return Err(invalid_tool(
                "the selected paid web-search provider requires one api_key credential binding",
            ));
        }
        if matches!(limit, StoredFileToolLimitV1::TelegramNotify { .. }) {
            return Err(invalid_tool(
                "the Telegram notifier requires one token credential binding",
            ));
        }
        return Ok(None);
    };
    match limit {
        StoredFileToolLimitV1::WebSearch { configuration } => {
            if web_search_forbids_key(configuration)
                || binding.name != WEB_SEARCH_API_KEY_SECRET_SLOT
                || binding.revision == 0
                || !binding.field_names.contains(&binding.field)
            {
                return Err(invalid_tool(
                    "web-search credential metadata does not match the frozen adapter contract",
                ));
            }
        }
        StoredFileToolLimitV1::TelegramNotify { .. } => {
            if binding.name != TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT
                || binding.field != TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT
                || binding.revision == 0
                || !binding.field_names.contains(&binding.field)
            {
                return Err(invalid_tool(
                    "Telegram notification credential metadata does not match the frozen adapter contract",
                ));
            }
        }
        _ => return Err(invalid_tool("unexpected tool credential binding")),
    }
    Ok(Some(StoredToolSecretBindingV1 {
        name: binding.name.clone(),
        credential_ref: binding.credential_ref.clone(),
        field: binding.field.clone(),
        field_names: binding.field_names.clone(),
        revision: binding.revision,
    }))
}

fn web_search_requires_key(configuration: &WebSearchConfigurationV1) -> bool {
    matches!(
        configuration.backend,
        WebSearchBackendV1::Brave | WebSearchBackendV1::Xai | WebSearchBackendV1::Deepseek
    ) || (matches!(
        configuration.backend,
        WebSearchBackendV1::Exa
            | WebSearchBackendV1::Parallel
            | WebSearchBackendV1::Firecrawl
            | WebSearchBackendV1::Tavily
            | WebSearchBackendV1::Keenable
    ) && configuration.provider_tier == WebSearchProviderTierV1::Paid)
}

fn web_search_forbids_key(configuration: &WebSearchConfigurationV1) -> bool {
    matches!(
        configuration.backend,
        WebSearchBackendV1::Keyless | WebSearchBackendV1::Duckduckgo | WebSearchBackendV1::Searxng
    ) || (matches!(
        configuration.backend,
        WebSearchBackendV1::Exa
            | WebSearchBackendV1::Parallel
            | WebSearchBackendV1::Firecrawl
            | WebSearchBackendV1::Tavily
            | WebSearchBackendV1::Keenable
    ) && configuration.provider_tier == WebSearchProviderTierV1::Free)
}

/// Validates the exact frozen Settings shape for one tool: every fixed field
/// must equal its declared value and every numeric field must fall inside its
/// declared range. Unknown or missing keys fail closed.
fn freeze_configuration(
    configuration: &Value,
    fixed: &[(&str, Value)],
    numerics: &[(&str, u64, u64)],
) -> Result<BTreeMap<String, usize>, WorkflowPipelineError> {
    let object = configuration
        .as_object()
        .ok_or_else(|| invalid_tool("tool configuration must be an object"))?;
    if object.len() != fixed.len() + numerics.len()
        || fixed
            .iter()
            .any(|(name, expected)| object.get(*name) != Some(expected))
    {
        return Err(invalid_tool(
            "tool configuration does not match the installed native adapter contract",
        ));
    }
    let mut frozen = BTreeMap::new();
    for (name, minimum, maximum) in numerics {
        let value = object
            .get(*name)
            .and_then(Value::as_u64)
            .filter(|value| (*minimum..=*maximum).contains(value))
            .ok_or_else(|| invalid_tool("tool configuration limit is invalid"))?;
        frozen.insert(
            (*name).to_owned(),
            usize::try_from(value)
                .map_err(|_| invalid_tool("tool configuration limit is invalid"))?,
        );
    }
    Ok(frozen)
}

fn file_read_schema() -> Value {
    super::tool_registry::native_tool("tool.files.read")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn file_search_schema() -> Value {
    super::tool_registry::native_tool("tool.files.search")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn file_list_schema() -> Value {
    super::tool_registry::native_tool("tool.files.list")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn file_grep_schema() -> Value {
    super::tool_registry::native_tool("tool.files.grep")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn file_edit_schema() -> Value {
    super::tool_registry::native_tool("tool.files.edit")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn file_write_schema() -> Value {
    super::tool_registry::native_tool("tool.files.write")
        .expect("installed native tool")
        .input_schema
        .clone()
}

/// Resolves the host executable when the Chat freezes its settings snapshot.
pub(crate) fn resolve_tool_executable(
    id: &str,
    configured: Option<&str>,
) -> Result<String, String> {
    let path = if let Some(path) = configured {
        stable_executable(PathBuf::from(path), "tool executable")?
    } else if matches!(id, SHELL_CAPABILITY_ID | jobs::START) {
        shell_program()?
    } else {
        python_program()?
    };
    Ok(path.to_string_lossy().into_owned())
}

fn shell_schema() -> Value {
    super::tool_registry::native_tool("tool.shell.host")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn python_schema() -> Value {
    super::tool_registry::native_tool("tool.python.host")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn todo_schema() -> Value {
    super::tool_registry::native_tool("tool.todo")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn goal_schema() -> Value {
    goal::schema()
}

/// The manifest schema of one question capability. Both question tools are
/// answered by the user, so neither has an executor-visible argument contract.
fn question_schema(capability_id: &str) -> Value {
    super::tool_registry::native_tool(capability_id)
        .expect("installed native tool")
        .input_schema
        .clone()
}

/// Whether this capability asks the user a question and therefore suspends the
/// Run for an answer instead of executing anything.
pub(crate) fn is_question_tool(capability_id: &str) -> bool {
    matches!(capability_id, ASK_USER_CAPABILITY_ID | BROWSE_CAPABILITY_ID)
}

/// Tools a delegated child never receives: further delegation and control, and
/// the question capabilities, because a child cannot answer for the user.
pub(crate) fn is_owner_only_tool(capability_id: &str) -> bool {
    is_subagent_tool(capability_id) || is_question_tool(capability_id)
}

/// Whether a recorded goal snapshot still carries an objective. Exposed to the
/// semantic fact projection so context and UI agree on what "live" means.
pub(crate) fn goal_is_live(state: &Value) -> bool {
    goal::is_live(state)
}

/// Applies a desktop-user goal change. The core command path owns when this is
/// called; the transition itself lives with the tool that shares the state.
pub(crate) fn apply_user_goal_change(text: &str, clear: bool) -> Result<Value, String> {
    goal::apply_user_change(text, clear)
}

fn web_search_schema() -> Value {
    super::tool_registry::native_tool("tool.web_search")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn web_fetch_schema() -> Value {
    super::tool_registry::native_tool("tool.web_fetch")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn web_extract_schema() -> Value {
    super::tool_registry::native_tool("tool.web_extract")
        .expect("installed native tool")
        .input_schema
        .clone()
}

fn subagent_schema() -> Value {
    native_tool_schema(SUBAGENT_CAPABILITY_ID)
}

/// Installed schema of one native tool, used to build the frozen matrix and
/// dispatch descriptors for tools whose schema is compile-time owned.
pub(crate) fn native_tool_schema(capability_id: &str) -> Value {
    super::tool_registry::native_tool(capability_id)
        .unwrap_or_else(|| panic!("installed native tool {capability_id}"))
        .input_schema
        .clone()
}

fn redact_tool_error(
    materialized: &Option<aworkit_capability_host::SecretMaterializationV1>,
    error: &str,
) -> String {
    materialized.as_ref().map_or_else(
        || error.to_owned(),
        |secret| secret.redactor().redact(error),
    )
}

fn bounded_activity_text(mut value: String) -> String {
    if value.len() <= MAXIMUM_ACTIVITY_TEXT_BYTES {
        return value;
    }
    let mut end = MAXIMUM_ACTIVITY_TEXT_BYTES;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    value.truncate(end);
    value.push('…');
    value
}

fn revalidate_optional_branch(
    workspace: &WorkspaceBindingV1,
    expected_branch: Option<&str>,
) -> Result<(), WorkflowPipelineError> {
    expected_branch.map_or(Ok(()), |expected| {
        revalidate_git_branch(&workspace.root, expected).map_err(WorkflowPipelineError::Authority)
    })
}

fn scope_for(capability_id: &str) -> &'static str {
    match capability_id {
        "tool.workspace_instructions" => "workspace_instructions.read",
        image_tools::READ => "image.read",
        image_tools::SCREENSHOT => "screen.capture",
        FILE_READ_CAPABILITY_ID => FILE_READ_SCOPE,
        FILE_SEARCH_CAPABILITY_ID => FILE_SEARCH_SCOPE,
        FILE_LIST_CAPABILITY_ID => FILE_LIST_SCOPE,
        FILE_GREP_CAPABILITY_ID => FILE_GREP_SCOPE,
        FILE_EDIT_CAPABILITY_ID => FILE_EDIT_SCOPE,
        FILE_WRITE_CAPABILITY_ID => FILE_WRITE_SCOPE,
        SHELL_CAPABILITY_ID => SHELL_SCOPE,
        id if jobs::is_job(id) => "host.jobs",
        PYTHON_CAPABILITY_ID => PYTHON_SCOPE,
        TODO_CAPABILITY_ID => TODO_SCOPE,
        GOAL_CAPABILITY_ID => GOAL_SCOPE,
        SKILL_CAPABILITY_ID => "skills.read",
        "tool.context" => "context.read",
        WEB_SEARCH_CAPABILITY_ID => WEB_SEARCH_SCOPE,
        WEB_FETCH_CAPABILITY_ID => WEB_FETCH_SCOPE,
        WEB_EXTRACT_CAPABILITY_ID => WEB_EXTRACT_SCOPE,
        TELEGRAM_NOTIFY_CAPABILITY_ID => TELEGRAM_NOTIFY_SCOPE,
        SUBAGENT_CAPABILITY_ID => SUBAGENT_SCOPE,
        id if is_external_agent_tool(id) => SUBAGENT_EXTERNAL_SCOPE,
        id if is_subagent_tool(id) => SUBAGENT_SCOPE,
        id if id.starts_with(MCP_CAPABILITY_PREFIX) => MCP_SCOPE,
        crate::runtime::comfyui::COMFYUI_NODE_TYPES_CAPABILITY_ID
        | crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID
        | crate::runtime::comfyui::COMFYUI_FREE_MEMORY_CAPABILITY_ID => {
            crate::runtime::comfyui::COMFYUI_AUTHORING_SCOPE
        }
        id if crate::runtime::comfyui::is_comfyui_workflow_capability(id) => {
            crate::runtime::comfyui::COMFYUI_RUN_SCOPE
        }
        _ => "invalid",
    }
}

/// Recognises the dispatcher's marker for an MCP exchange the peer parked.
fn mcp_pending_input(result: &Value) -> Option<McpPendingInputV1> {
    if result.get("status").and_then(Value::as_str) != Some("awaiting_client_input") {
        return None;
    }
    serde_json::from_value(result.get("pendingInput")?.clone()).ok()
}

/// Projects the peer's request into the durable question the user answers.
///
/// Only a form elicitation with one renderable field becomes a question; every
/// other request kind returns `None` so the caller reports the peer's own
/// wording instead of asking something unanswerable.
fn mcp_question(pending: &McpPendingInputV1) -> Option<question::QuestionChallengeV1> {
    let request = pending
        .requests
        .iter()
        .find(|request| request.kind == McpInputKindV1::Elicitation)?;
    request.field.as_ref()?;
    let options = request
        .choices
        .iter()
        .take(8)
        .map(|choice| question::QuestionOptionV1 {
            id: choice.value.clone(),
            label: choice.label.clone(),
            description: None,
        })
        .collect::<Vec<_>>();
    if options.is_empty() && !request.allow_free_text {
        return None;
    }
    Some(question::QuestionChallengeV1 {
        kind: question::QuestionKindV1::Choice,
        prompt: request.message.clone(),
        title: request.title.clone(),
        options,
        allow_free_text: request.allow_free_text,
        default_option_id: None,
        extensions: Vec::new(),
    })
}

/// Maps a settled MCP outcome without a result payload to a model-safe error
/// sentence. The session manager already committed the exact effect class;
/// this text never claims knowledge the evidence does not contain.
fn mcp_outcome_error(outcome: &McpCallOutcomeV1) -> String {
    let base = match outcome.outcome.disposition {
        OutcomeDispositionV1::FailedDefiniteNotStarted => {
            "the call definitely did not start".to_owned()
        }
        OutcomeDispositionV1::FailedKnownStarted => "the call started but failed".to_owned(),
        OutcomeDispositionV1::CancelledWithEvidence => "the call was cancelled".to_owned(),
        OutcomeDispositionV1::OutcomeUncertain => {
            "the call outcome is uncertain and will not be replayed".to_owned()
        }
        OutcomeDispositionV1::Succeeded => {
            "the server reported success without a result payload".to_owned()
        }
        OutcomeDispositionV1::AwaitingClientInput => {
            "the server is waiting for an answer before it can finish".to_owned()
        }
    };
    match &outcome.pending_input {
        // The server is blocked on a client-side round trip this app cannot
        // complete yet; say so instead of implying the tool itself failed.
        Some(input) => format!("{base}; {}", input.message),
        None => base,
    }
}

fn current_epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn canonical_hash<T: Serialize>(value: &T) -> Result<String, WorkflowPipelineError> {
    super::digest::canonical_hash(value).map_err(WorkflowPipelineError::Store)
}

fn digest_id(prefix: &str, material: &str) -> Result<StableId, WorkflowPipelineError> {
    let digest = super::digest::digest_bytes(material.as_bytes());
    stable(&format!("{prefix}.{}", &digest[..40]))
}

fn stable(value: &str) -> Result<StableId, WorkflowPipelineError> {
    StableId::parse(value.to_owned())
        .map_err(|error| WorkflowPipelineError::InvalidInput(error.to_string()))
}

fn invalid_tool(message: &str) -> WorkflowPipelineError {
    WorkflowPipelineError::InvalidInput(message.to_owned())
}

fn broker_error(error: BrokerError) -> WorkflowPipelineError {
    WorkflowPipelineError::Broker(error.to_string())
}

fn local_store_error(error: StoreError) -> WorkflowPipelineError {
    WorkflowPipelineError::Store(error.to_string())
}

fn json_error(error: impl std::fmt::Display) -> WorkflowPipelineError {
    WorkflowPipelineError::Store(error.to_string())
}

#[cfg(test)]
mod tests {
    use aworkit_capability_host::{
        AdapterRegistry, McpInputOptionV1, McpInputRequestV1, ModelAssistantContentV1,
        ModelToolCallV1, ModelToolResultV1,
    };
    use aworkit_protocol::{AttestedExtensionSetV1, attested_extension_set_hash_v1};
    use tempfile::TempDir;

    use super::*;

    fn manifest(
        id: &str,
        binding: CapabilityBindingV1,
    ) -> Result<AuthorityManifestV1, WorkflowPipelineError> {
        Ok(AuthorityManifestV1 {
            manifest_id: stable(id)?,
            manifest_hash: format!("sha256:{}", "1".repeat(64)),
            capability_bindings: vec![binding],
            summary: "test project-file authority".into(),
        })
    }

    fn read_call(call_id: &str, path: &str) -> ModelToolCallV1 {
        ModelToolCallV1 {
            call_id: call_id.into(),
            provider_call_id: Some(call_id.into()),
            capability_id: FILE_READ_CAPABILITY_ID.into(),
            name: FILE_READ_PROVIDER_NAME.into(),
            arguments: json!({"path":path}),
            provider_context: None,
        }
    }

    fn elicitation_request(
        field: Option<&str>,
        choices: &[&str],
        allow_free_text: bool,
    ) -> McpInputRequestV1 {
        McpInputRequestV1 {
            id: "confirm".into(),
            kind: McpInputKindV1::Elicitation,
            message: "Pick a release channel".into(),
            field: field.map(str::to_owned),
            title: Some("Release channel".into()),
            choices: choices
                .iter()
                .map(|value| McpInputOptionV1 {
                    value: (*value).into(),
                    label: (*value).into(),
                })
                .collect(),
            allow_free_text,
        }
    }

    fn pending(request: McpInputRequestV1) -> McpPendingInputV1 {
        McpPendingInputV1 {
            requests: vec![request],
            message: "The MCP server needs an answer.".into(),
            request_state: Some("opaque-state".into()),
        }
    }

    #[test]
    fn an_mcp_elicitation_is_asked_with_the_choices_the_server_offered() {
        // The peer's enum becomes the question's labelled options, in its order,
        // so the answer the user picks is the value the server expects back.
        let asked = mcp_question(&pending(elicitation_request(
            Some("channel"),
            &["stable", "beta"],
            false,
        )))
        .expect("a single enum property is renderable");
        assert_eq!(asked.kind, question::QuestionKindV1::Choice);
        assert_eq!(asked.prompt, "Pick a release channel");
        assert_eq!(asked.title.as_deref(), Some("Release channel"));
        assert_eq!(
            asked
                .options
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>(),
            ["stable", "beta"]
        );
        assert!(!asked.allow_free_text);

        // A single string property with no enum is asked as free text.
        let free = mcp_question(&pending(elicitation_request(Some("name"), &[], true)))
            .expect("a single string property is renderable");
        assert!(free.options.is_empty());
        assert!(free.allow_free_text);
    }

    #[test]
    fn an_mcp_request_the_question_surface_cannot_render_is_reported_not_asked() {
        // No schema field: there is nothing an answer could be attached to.
        assert!(
            mcp_question(&pending(elicitation_request(None, &["stable"], false))).is_none(),
            "an unprojected form is never turned into a question"
        );
        // A request kind that needs no user is never asked either.
        let sampling = McpInputRequestV1 {
            kind: McpInputKindV1::Sampling,
            ..elicitation_request(Some("channel"), &["stable"], false)
        };
        assert!(mcp_question(&pending(sampling)).is_none());
    }

    #[test]
    fn only_the_dispatcher_marker_is_read_back_as_pending_input() {
        let marker = json!({
            "status": "awaiting_client_input",
            "pendingInput": { "requests": [], "message": "waiting", "requestState": "state-1" },
        });
        let parsed = mcp_pending_input(&marker).expect("the dispatcher marker is recognised");
        assert_eq!(parsed.request_state.as_deref(), Some("state-1"));

        // An ordinary tool result is never mistaken for a suspension marker.
        assert!(mcp_pending_input(&json!({"structuredContent": {"rounds": 2}})).is_none());
        assert!(mcp_pending_input(&json!({"status": "awaiting_client_input"})).is_none());
    }

    #[test]
    fn approval_copy_names_and_shows_git_shell_commands() {
        let call = ModelToolCallV1 {
            call_id: "call.git-status".into(),
            provider_call_id: Some("call.git-status".into()),
            capability_id: SHELL_CAPABILITY_ID.into(),
            name: SHELL_PROVIDER_NAME.into(),
            arguments: json!({"command":"git status --short && git log -5"}),
            provider_context: None,
        };

        let (title, message) = tool_approval_copy(&call);

        assert_eq!(title, "Allow Git shell command?");
        assert!(message.contains("host shell command containing Git operations"));
        assert!(message.contains("git status --short && git log -5"));
    }

    #[test]
    fn approval_copy_shows_non_shell_tool_arguments() {
        let call = ModelToolCallV1 {
            call_id: "call.edit".into(),
            provider_call_id: Some("call.edit".into()),
            capability_id: FILE_EDIT_CAPABILITY_ID.into(),
            name: FILE_EDIT_PROVIDER_NAME.into(),
            arguments: json!({"path":"README.md","patch":"replacement"}),
            provider_context: None,
        };

        let (title, message) = tool_approval_copy(&call);

        assert_eq!(title, "Allow file edit?");
        assert!(message.contains("README.md"));
        assert!(message.contains("replacement"));
    }

    #[test]
    fn legacy_approval_challenge_defaults_the_new_display_title() {
        let challenge: ToolApprovalChallengeV1 = serde_json::from_value(json!({
            "decisionId":"invoke.legacy",
            "invocationId":"invoke.legacy",
            "nonce":"approval.legacy",
            "expiresEpochMillis":123,
            "capabilityId":"tool.shell.host",
            "callId":"call.legacy",
            "summary":"The model requested tool tool.shell.host."
        }))
        .unwrap();

        assert!(challenge.title.is_empty());
    }

    fn stage_pending(
        authority: &BoundFileToolAuthorityV1,
        outer_invocation_id: &StableId,
        call: &ModelToolCallV1,
    ) -> (StableId, StableId) {
        let binding = authority.context.bindings.first().expect("tool binding");
        let manifest_binding = authority
            .context
            .manifest
            .capability_bindings
            .iter()
            .find(|candidate| candidate.capability_id.as_str() == binding.capability_id)
            .cloned()
            .expect("manifest binding");
        let record = authority
            .prepare_invocation_record(
                outer_invocation_id,
                1,
                call,
                binding,
                manifest_binding,
                None,
            )
            .expect("invocation record");
        let proposal_id = record.proposal.proposal_id.clone();
        authority
            .runtime
            .records
            .record_invocation(&record)
            .expect("record pending invocation");
        let broker = DurableInvocationBroker::new(
            authority.runtime.ledger.clone(),
            TOOL_APPROVAL_TTL_MILLIS,
        );
        match broker
            .propose(
                &legacy_manifest(&authority.context.manifest),
                record.proposal,
                current_epoch_millis(),
            )
            .expect("authorize pending invocation")
        {
            BrokerDecisionV1::DispatchReady(dispatch) => (dispatch.invocation_id, proposal_id),
            BrokerDecisionV1::AwaitingApproval(challenge) => {
                let decision = broker
                    .resolve_approval(
                        &legacy_manifest(&authority.context.manifest),
                        &ApprovalResponseV1 {
                            invocation_id: challenge.invocation_id,
                            nonce: challenge.nonce,
                            approved: true,
                            now_epoch_millis: current_epoch_millis(),
                        },
                    )
                    .unwrap();
                let BrokerDecisionV1::DispatchReady(dispatch) = decision else {
                    panic!("unexpected decision")
                };
                (dispatch.invocation_id, proposal_id)
            }
            other => panic!("unexpected pending decision: {other:?}"),
        }
    }

    #[test]
    fn dispatch_is_scoped_to_its_invocation_and_frozen_manifest() {
        let root = TempDir::new().expect("root");
        let workspace_a = root.path().join("workspace-a");
        let workspace_b = root.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).expect("workspace A");
        std::fs::create_dir_all(&workspace_b).expect("workspace B");
        std::fs::write(workspace_a.join("notes.txt"), "first run").expect("file A");
        std::fs::write(workspace_b.join("notes.txt"), "second run").expect("file B");

        let projects = ProjectCoordinator::open(root.path().join("projects")).expect("projects");
        let descriptors = file_tool_descriptors().expect("descriptors");
        let mut registry = AdapterRegistry::default();
        for descriptor in descriptors.values() {
            registry
                .register_capability(descriptor.clone())
                .expect("register descriptor");
        }
        let generation = ProcessGeneration(19);
        let mut attested = AttestedExtensionSetV1 {
            host_id: stable("host.tool-manifest-test").expect("host ID"),
            host_generation: generation,
            host_protocol: 1,
            extensions: Vec::new(),
            set_hash: String::new(),
        };
        attested.set_hash = attested_extension_set_hash_v1(&attested).expect("attestation hash");
        let frozen = registry
            .materialize_attested_set(&attested)
            .expect("frozen registry");
        let core_key = Arc::new(CoreAuthenticationKey::random().expect("core key"));
        let host = Arc::new(
            CapabilityHost::from_attested_registry(frozen, core_key.copy(), 2)
                .expect("capability host"),
        );
        let runtime = FileToolAuthorityRuntimeV1::open(
            &root.path().join("tool-invocations.sqlite3"),
            crate::runtime::images::ChatImageStore::new(root.path()),
            projects.clone(),
            host,
            descriptors.clone(),
            generation,
            core_key,
            Arc::new(aworkit_trusted_core::NativeCredentialStore::new()),
        )
        .expect("tool authority");
        let tool = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: FILE_READ_CAPABILITY_ID.into(),
            configuration: json!({
                "authorityMode":"project_files",
                "effect":"read",
                "maximumBytes":PROJECT_FILE_READ_MAXIMUM_BYTES_V1,
            }),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("frozen tool")
        .remove(0);
        let capability_binding = file_tool_capability_binding(
            &tool,
            descriptors
                .get(FILE_READ_CAPABILITY_ID)
                .expect("read descriptor"),
        )
        .expect("capability binding");
        let authority_a = runtime.bind(FrozenFileToolAuthorityContextV1 {
            delegation: None,
            chat_id: "chat.fixture".into(),
            approvals: Default::default(),
            review_messages: Vec::new(),
            manifest: manifest("manifest.tool-run-a", capability_binding.clone())
                .expect("manifest A"),
            run_id: stable("run.tool-run-a").expect("run A"),
            request_id: stable("command.tool-run-a").expect("request A"),
            node_id: stable("agent.1").expect("node"),
            workspace: projects
                .resolve_workspace_v1(&workspace_a)
                .expect("binding A"),
            project_branch: None,
            bindings: vec![tool.clone()],
            deadline_epoch_millis: current_epoch_millis().saturating_add(60_000),
            model_gateway: None,
            model_binding_id: None,
            model_version_hash: None,
            model_context: serde_json::json!({}),
            maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            mcp_manifests: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        });
        let authority_b = runtime.bind(FrozenFileToolAuthorityContextV1 {
            delegation: None,
            chat_id: "chat.fixture".into(),
            approvals: Default::default(),
            review_messages: Vec::new(),
            manifest: manifest("manifest.tool-run-b", capability_binding.clone())
                .expect("manifest B"),
            run_id: stable("run.tool-run-b").expect("run B"),
            request_id: stable("command.tool-run-b").expect("request B"),
            node_id: stable("agent.1").expect("node"),
            workspace: projects
                .resolve_workspace_v1(&workspace_b)
                .expect("binding B"),
            project_branch: None,
            bindings: vec![tool.clone()],
            deadline_epoch_millis: current_epoch_millis().saturating_add(60_000),
            model_gateway: None,
            model_binding_id: None,
            model_version_hash: None,
            model_context: serde_json::json!({}),
            maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            mcp_manifests: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        });
        let outer_a = stable("invocation.outer-tool-run-a").expect("outer A");
        let outer_b = stable("invocation.outer-tool-run-b").expect("outer B");
        let call_a = read_call("call.tool-run-a", "notes.txt");
        let call_b = read_call("call.tool-run-b", "notes.txt");

        let (pending_a, _) = stage_pending(&authority_a, &outer_a, &call_a);
        let settled_b = authority_b
            .invoke_v1(&outer_b, 1, &call_b, &CancellationToken::default())
            .expect("second Run executes only its own invocation");
        assert_eq!(settled_b.result.content["content"], "second run");
        assert!(
            runtime
                .records
                .outcome(&pending_a)
                .expect("sibling pending outcome")
                .is_none()
        );
        assert!(
            runtime
                .ledger
                .settlement(&pending_a)
                .expect("sibling settlement")
                .is_none()
        );

        let settled_a = authority_a
            .invoke_v1(&outer_a, 1, &call_a, &CancellationToken::default())
            .expect("first Run resumes its own pending dispatch");
        assert_eq!(settled_a.result.content["content"], "first run");
        assert!(settled_a.activity.replayed);
        assert!(
            [pending_a, settled_b.activity.invocation_id]
                .iter()
                .all(|invocation_id| runtime
                    .ledger
                    .settlement(invocation_id)
                    .expect("settlement")
                    .is_some_and(|(_, uncertain)| !uncertain))
        );

        let expired_authority = runtime.bind(FrozenFileToolAuthorityContextV1 {
            delegation: None,
            chat_id: "chat.fixture".into(),
            approvals: Default::default(),
            review_messages: Vec::new(),
            manifest: manifest("manifest.tool-run-expired", capability_binding.clone())
                .expect("expired manifest"),
            run_id: stable("run.tool-run-expired").expect("expired run"),
            request_id: stable("command.tool-run-expired").expect("expired request"),
            node_id: stable("agent.1").expect("node"),
            workspace: projects
                .resolve_workspace_v1(&workspace_a)
                .expect("expired binding"),
            project_branch: None,
            bindings: vec![tool.clone()],
            deadline_epoch_millis: current_epoch_millis().saturating_sub(1),
            model_gateway: None,
            model_binding_id: None,
            model_version_hash: None,
            model_context: serde_json::json!({}),
            maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            mcp_manifests: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        });
        let expired_result = expired_authority
            .invoke_v1(
                &stable("invocation.outer-tool-run-expired").expect("expired outer"),
                1,
                &read_call("call.tool-run-expired", "notes.txt"),
                &CancellationToken::default(),
            )
            .expect("legacy finite deadline must not terminate an Agent tool call");
        assert!(expired_result.result.is_error);

        let workspace_c = root.path().join("workspace-c");
        std::fs::create_dir_all(workspace_c.join(".git")).expect("workspace C Git metadata");
        std::fs::write(workspace_c.join("notes.txt"), "must not dispatch").expect("file C");
        std::fs::write(
            workspace_c.join(".git/HEAD"),
            b"ref: refs/heads/feature/frozen\n",
        )
        .expect("frozen HEAD");
        let authority_c = runtime.bind(FrozenFileToolAuthorityContextV1 {
            delegation: None,
            chat_id: "chat.fixture".into(),
            approvals: Default::default(),
            review_messages: Vec::new(),
            manifest: manifest("manifest.tool-run-c", capability_binding).expect("manifest C"),
            run_id: stable("run.tool-run-c").expect("run C"),
            request_id: stable("command.tool-run-c").expect("request C"),
            node_id: stable("agent.1").expect("node"),
            workspace: projects
                .resolve_workspace_v1(&workspace_c)
                .expect("binding C"),
            project_branch: Some("feature/frozen".into()),
            bindings: vec![tool],
            deadline_epoch_millis: current_epoch_millis().saturating_add(60_000),
            model_gateway: None,
            model_binding_id: None,
            model_version_hash: None,
            model_context: serde_json::json!({}),
            maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
            mcp_manifests: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        });
        let outer_c = stable("invocation.outer-tool-run-c").expect("outer C");
        let call_c = read_call("call.tool-run-c", "notes.txt");
        let (pending_c, proposal_c) = stage_pending(&authority_c, &outer_c, &call_c);
        std::fs::write(
            workspace_c.join(".git/HEAD"),
            b"ref: refs/heads/feature/drifted\n",
        )
        .expect("branch switch");
        let broker = DurableInvocationBroker::new(runtime.ledger.clone(), TOOL_APPROVAL_TTL_MILLIS);
        let _ = broker.deliver_pending_dispatch_for(
            &pending_c,
            &FileToolHostPortV1 {
                runtime: runtime.clone(),
                context: authority_c.context.clone(),
                run_events: authority_c.run_events.clone(),
            },
        );
        assert!(
            runtime
                .ledger
                .settlement(&pending_c)
                .expect("branch-drift settlement")
                .is_some_and(|(_, uncertain)| !uncertain)
        );
        assert!(
            runtime
                .records
                .outcome(&pending_c)
                .expect("branch-drift outcome lookup")
                .is_none(),
            "host must reject branch drift before the file adapter executes"
        );
        let record_c = runtime
            .records
            .invocation(&proposal_c)
            .expect("rejected invocation read")
            .expect("rejected invocation");
        let replay_decision = broker
            .propose(
                &legacy_manifest(&authority_c.context.manifest),
                record_c.proposal,
                current_epoch_millis(),
            )
            .expect("replay rejected proposal");
        let rejected = authority_c
            .complete_broker_decision(
                broker,
                &proposal_c,
                replay_decision,
                true,
                &call_c,
                &CancellationToken::default(),
                &record_c.outer_invocation_id,
                record_c.turn,
                None,
            )
            .expect("definite pre-start rejection must return to the model");
        assert!(rejected.result.is_error);
        assert_eq!(rejected.result.content["error"], "tool_not_started");
        assert_eq!(rejected.activity.status, "failed");
        assert!(rejected.activity.replayed);
        assert!(
            authority_c
                .invoke_v1(
                    &stable("invocation.outer-tool-run-c-second").expect("outer C second"),
                    1,
                    &read_call("call.tool-run-c-second", "notes.txt"),
                    &CancellationToken::default(),
                )
                .unwrap_err()
                .to_string()
                .contains("Git HEAD drifted")
        );
    }

    #[test]
    fn search_contract_keeps_one_worst_case_exchange_persistence_safe() {
        let binding = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: FILE_SEARCH_CAPABILITY_ID.into(),
            configuration: json!({
                "authorityMode":"project_files",
                "effect":"search",
                "maximumResults":PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1,
            }),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("search binding")
        .remove(0);
        let path = "p".repeat(4096);
        let query = "\u{1}".repeat(MAXIMUM_FILE_SEARCH_QUERY_BYTES);
        let arguments = json!({"path":path,"query":query});
        validate_call_arguments(&binding, &arguments).expect("maximum search arguments");
        let call = ModelToolCallV1 {
            call_id: "call.search-bound".into(),
            provider_call_id: Some("call.search-bound".into()),
            capability_id: FILE_SEARCH_CAPABILITY_ID.into(),
            name: FILE_SEARCH_PROVIDER_NAME.into(),
            arguments: arguments.clone(),
            provider_context: None,
        };
        let exchange = ModelToolExchangeV1 {
            assistant_content: vec![ModelAssistantContentV1::ToolCall { call }],
            results: vec![ModelToolResultV1 {
                images: Vec::new(),
                call_id: "call.search-bound".into(),
                content: json!({
                    "path":arguments["path"],
                    "query":arguments["query"],
                    "offsets":vec![1_048_575_u64; usize::try_from(PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1).unwrap()],
                    "contentHash":format!("sha256:{}", "a".repeat(64)),
                    "bytesObserved":1_048_576,
                }),
                is_error: false,
            }],
        };
        assert!(serde_json::to_vec(&exchange).unwrap().len() <= 512 * 1024);

        let oversized = json!({
            "path":"notes.txt",
            "query":"x".repeat(MAXIMUM_FILE_SEARCH_QUERY_BYTES + 1),
        });
        assert!(validate_call_arguments(&binding, &oversized).is_err());
    }

    #[test]
    fn todo_contract_advertises_and_accepts_in_progress() {
        let binding = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: TODO_CAPABILITY_ID.into(),
            configuration: json!({"authorityMode":"run_todo"}),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("todo binding")
        .remove(0);
        assert_eq!(
            binding.input_schema["properties"]["todos"]["items"]["properties"]["status"]["enum"],
            json!(["pending", "in_progress", "completed"])
        );
        validate_call_arguments(
            &binding,
            &json!({"todos":[{"content":"Investigate","status":"in_progress"}]}),
        )
        .expect("in-progress todo");
        let descriptor = file_tool_descriptors()
            .expect("descriptors")
            .remove(TODO_CAPABILITY_ID)
            .expect("todo descriptor");
        assert_eq!(descriptor.version, TODO_TOOL_ADAPTER_VERSION);
    }

    #[test]
    fn web_search_contract_accepts_bounded_limit_and_freshness_controls() {
        let binding = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: WEB_SEARCH_CAPABILITY_ID.into(),
            configuration: serde_json::to_value(WebSearchConfigurationV1::default())
                .expect("web-search configuration"),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("web-search binding")
        .remove(0);

        assert_eq!(
            binding.input_schema["properties"]["limit"]["default"],
            json!(5)
        );
        validate_call_arguments(&binding, &json!({"query":"rust web search"}))
            .expect("default limit");
        validate_call_arguments(&binding, &json!({"query":"rust web search","limit":100}))
            .expect("maximum limit");
        validate_call_arguments(
            &binding,
            &json!({"query":"rust web search","freshness":"current"}),
        )
        .expect("explicit current freshness");
        for invalid in [
            json!({"query":"rust web search","limit":0}),
            json!({"query":"rust web search","limit":101}),
            json!({"query":"rust web search","limit":1.5}),
            json!({"query":"rust web search","freshness":"recent-ish"}),
            json!({"query":"rust web search","unexpected":true}),
        ] {
            assert!(validate_call_arguments(&binding, &invalid).is_err());
        }
        let descriptor = file_tool_descriptors()
            .expect("descriptors")
            .remove(WEB_SEARCH_CAPABILITY_ID)
            .expect("web-search descriptor");
        assert_eq!(descriptor.version, WEB_SEARCH_TOOL_ADAPTER_VERSION);
        assert_eq!(
            descriptor.secret_slots,
            vec![WEB_SEARCH_API_KEY_SECRET_SLOT.to_owned()]
        );
    }

    /// One frozen notifier binding with the token lease a real Chat freeze
    /// produces, so argument validation can be exercised without a socket.
    fn telegram_notify_binding(configuration: Value) -> StoredFileToolBindingV1 {
        freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: TELEGRAM_NOTIFY_CAPABILITY_ID.into(),
            configuration,
            credential_bindings: vec![WorkflowToolCredentialBindingV1 {
                name: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.into(),
                credential_ref: stable("credential.telegram-test").expect("credential ID"),
                field: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.into(),
                field_names: BTreeSet::from([TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned()]),
                revision: 1,
            }],
            definition: None,
        }])
        .expect("telegram notify binding")
        .remove(0)
    }

    #[test]
    fn telegram_notify_freezes_only_the_paired_chat_and_the_token_lease() {
        let binding = telegram_notify_binding(json!({"chatId":"-1001234567890"}));
        assert_eq!(binding.capability_id, TELEGRAM_NOTIFY_CAPABILITY_ID);
        assert_eq!(binding.provider_name, TELEGRAM_NOTIFY_PROVIDER_NAME);
        assert_eq!(
            binding.limit,
            StoredFileToolLimitV1::TelegramNotify {
                chat_id: "-1001234567890".into()
            }
        );
        assert!(
            !binding.requires_approval,
            "a notification is auto-approved"
        );
        let secret = binding.secret.as_ref().expect("frozen token lease");
        assert_eq!(secret.field, TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT);
        assert_eq!(secret.revision, 1);

        let descriptor = file_tool_descriptors()
            .expect("descriptors")
            .remove(TELEGRAM_NOTIFY_CAPABILITY_ID)
            .expect("telegram notify descriptor");
        assert_eq!(descriptor.kind, CapabilityKind::Notify);
        assert_eq!(descriptor.side_effect, SideEffectClass::NonIdempotent);
        assert_eq!(
            descriptor.allowed_scopes,
            vec![TELEGRAM_NOTIFY_SCOPE.to_owned()]
        );
        assert_eq!(
            descriptor.secret_slots,
            vec![TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned()]
        );
        assert!(!descriptor.requires_workspace);
    }

    #[test]
    fn an_unconfigured_notifier_freezes_without_a_recipient() {
        let frozen = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: TELEGRAM_NOTIFY_CAPABILITY_ID.into(),
            configuration: json!({}),
            credential_bindings: vec![],
            definition: None,
        }])
        .expect("an unconfigured notifier still freezes");
        assert!(matches!(
            &frozen[0].limit,
            StoredFileToolLimitV1::TelegramNotify { chat_id } if chat_id.is_empty()
        ));
    }

    #[test]
    fn telegram_notify_freezes_only_a_numeric_paired_chat() {
        for invalid in [
            json!({"chatId":"@"}),
            json!({"chatId":"12a"}),
            json!({"chatId":""}),
            json!({"chatId":1234}),
            json!({"chatId":"1","chatLabel":"Timo"}),
        ] {
            assert!(
                freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
                    options: Default::default(),
                    capability_id: TELEGRAM_NOTIFY_CAPABILITY_ID.into(),
                    configuration: invalid.clone(),
                    credential_bindings: vec![WorkflowToolCredentialBindingV1 {
                        name: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.into(),
                        credential_ref: stable("credential.telegram-test").expect("credential ID"),
                        field: TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.into(),
                        field_names: BTreeSet::from([TELEGRAM_NOTIFY_TOKEN_SECRET_SLOT.to_owned()]),
                        revision: 1,
                    }],
                    definition: None,
                }])
                .is_err(),
                "{invalid} must be refused"
            );
        }
        // Without a token lease the notifier would only fail later; refuse it
        // at freeze and keep the model from seeing a capability that cannot send.
        let error = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: TELEGRAM_NOTIFY_CAPABILITY_ID.into(),
            configuration: json!({"chatId":"42"}),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect_err("a token lease is required");
        assert!(
            error.to_string().contains("token credential binding"),
            "{error}"
        );
    }

    #[test]
    fn telegram_notify_accepts_one_bounded_message_and_a_severity() {
        let binding = telegram_notify_binding(json!({"chatId":"42"}));
        for valid in [
            json!({"message":"Resident stopped"}),
            json!({"message":"Resident stopped","severity":"info"}),
            json!({"message":"Resident stopped","severity":"warning"}),
            json!({"message":"Resident stopped","severity":"urgent"}),
            json!({"message":"x".repeat(MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS)}),
        ] {
            validate_call_arguments(&binding, &valid)
                .unwrap_or_else(|error| panic!("{valid} must be accepted: {error}"));
        }
        for invalid in [
            // Missing text.
            json!({}),
            // Empty or whitespace-only text.
            json!({"message":""}),
            json!({"message":"   "}),
            // Over the 4000-character bound.
            json!({"message":"x".repeat(MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS + 1)}),
            // A severity the contract does not define.
            json!({"message":"hi","severity":"loud"}),
            // The model may never choose the recipient.
            json!({"message":"hi","chatId":"42"}),
            json!({"message":"hi","chat_id":"42"}),
            // Unknown arguments fail closed.
            json!({"message":"hi","unexpected":true}),
        ] {
            assert!(
                validate_call_arguments(&binding, &invalid).is_err(),
                "{invalid} must be refused"
            );
        }
    }

    #[test]
    fn telegram_notify_urgent_prefixes_the_exact_sent_text() {
        assert_eq!(
            telegram_notify_text(&json!({"message":"Disk almost full"})).unwrap(),
            "Disk almost full"
        );
        assert_eq!(
            telegram_notify_text(&json!({"message":"Disk almost full","severity":"warning"}))
                .unwrap(),
            "Disk almost full"
        );
        assert_eq!(
            telegram_notify_text(&json!({"message":"Disk almost full","severity":"urgent"}))
                .unwrap(),
            "⚠️ Disk almost full"
        );
        // The urgent marker still has to fit Telegram's own message bound.
        assert!(
            telegram_notify_text(&json!({
                "message":"😀".repeat(MAXIMUM_TELEGRAM_MESSAGE_CHARACTERS),
                "severity":"urgent"
            }))
            .is_err()
        );
    }

    #[test]
    fn telegram_notify_freezes_settings_and_refuses_a_disabled_or_unpaired_bot() {
        let tool = || {
            super::super::tool_registry::native_defaults()
                .into_iter()
                .find(|tool| tool.id == TELEGRAM_NOTIFY_CAPABILITY_ID)
                .expect("installed notify tool")
        };
        let ready = |telegram: &mut super::super::settings_v2::TelegramConfigurationV2| {
            telegram.credential_ref = Some("credential.telegram".into());
            telegram.paired_user_id = Some("424242".into());
            telegram.notification_chat_id = Some("424242".into());
        };

        let mut disabled = super::super::settings_v2::TelegramConfigurationV2::default();
        ready(&mut disabled);
        disabled.enabled = false;
        let error = freeze_telegram_notify_settings(&mut tool(), &disabled)
            .expect_err("a disabled bot cannot notify");
        assert!(error.contains("Settings → Telegram"), "{error}");
        assert!(error.contains("disabled"), "{error}");

        let mut tokenless = super::super::settings_v2::TelegramConfigurationV2 {
            enabled: true,
            ..Default::default()
        };
        ready(&mut tokenless);
        tokenless.credential_ref = None;
        let error = freeze_telegram_notify_settings(&mut tool(), &tokenless)
            .expect_err("a bot without a token cannot notify");
        assert!(error.contains("Settings → Telegram"), "{error}");
        assert!(error.contains("bot token"), "{error}");

        let mut unpaired = super::super::settings_v2::TelegramConfigurationV2 {
            enabled: true,
            ..Default::default()
        };
        ready(&mut unpaired);
        unpaired.paired_user_id = None;
        unpaired.notification_chat_id = None;
        let error = freeze_telegram_notify_settings(&mut tool(), &unpaired)
            .expect_err("an unpaired bot cannot notify");
        assert!(error.contains("Settings → Telegram"), "{error}");
        assert!(error.contains("not paired"), "{error}");

        let mut ready_bot = super::super::settings_v2::TelegramConfigurationV2 {
            enabled: true,
            ..Default::default()
        };
        ready(&mut ready_bot);
        let mut tool = tool();
        freeze_telegram_notify_settings(&mut tool, &ready_bot).expect("ready bot freezes");
        assert_eq!(tool.configuration["chatId"], json!("424242"));
        assert_eq!(tool.credential_bindings.len(), 1);
        assert_eq!(tool.credential_bindings[0].name, "token");
        assert_eq!(tool.credential_bindings[0].field, "token");
        assert_eq!(
            tool.credential_bindings[0].credential_ref,
            "credential.telegram"
        );
    }

    #[test]
    fn web_extract_contract_accepts_multiple_urls_and_keeps_web_fetch_legacy_shape() {
        let configuration = json!({
            "maximumDownloadBytes":WEB_FETCH_MAXIMUM_DOWNLOAD_BYTES_V1,
            "maximumExtractBytes":WEB_FETCH_MAXIMUM_EXTRACT_BYTES_V1,
        });
        let extract = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: WEB_EXTRACT_CAPABILITY_ID.into(),
            configuration: configuration.clone(),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("web-extract binding")
        .remove(0);
        assert_eq!(extract.provider_name, WEB_EXTRACT_PROVIDER_NAME);
        validate_call_arguments(
            &extract,
            &json!({"urls":["https://example.com","https://example.org"],"char_limit":4096}),
        )
        .expect("multi-page extract");
        assert!(validate_call_arguments(&extract, &json!({"url":"https://example.com"})).is_err());

        let fetch = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: WEB_FETCH_CAPABILITY_ID.into(),
            configuration,
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("legacy web-fetch binding")
        .remove(0);
        validate_call_arguments(&fetch, &json!({"url":"https://example.com"}))
            .expect("legacy single-page fetch");
        for mode in ["metadata", "full"] {
            validate_call_arguments(
                &fetch,
                &json!({"url":"https://example.com/feed", "feedContent":mode}),
            )
            .unwrap();
            validate_call_arguments(
                &extract,
                &json!({"urls":["https://example.com/feed"], "feedContent":mode}),
            )
            .unwrap();
        }
        assert!(
            validate_call_arguments(
                &fetch,
                &json!({"url":"https://example.com/feed", "feedContent":"invalid"})
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_web_search_limit_decodes_as_canonical_v2_configuration() {
        let binding = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: WEB_SEARCH_CAPABILITY_ID.into(),
            configuration: serde_json::to_value(WebSearchConfigurationV1::default())
                .expect("web-search configuration"),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("web-search binding")
        .remove(0);
        let mut stored = serde_json::to_value(binding).expect("stored binding");
        stored["limit"] = json!({"kind":"web_search","maximum_results":8});

        let restored: StoredFileToolBindingV1 =
            serde_json::from_value(stored).expect("legacy binding migration");
        let StoredFileToolLimitV1::WebSearch { configuration } = &restored.limit else {
            panic!("expected web-search limit");
        };
        assert_eq!(configuration.maximum_results, 8);
        assert_eq!(configuration.backend, WebSearchBackendV1::Automatic);
        assert!(configuration.keyless_fallback);

        let canonical = serde_json::to_value(restored).expect("canonical binding");
        assert!(canonical["limit"].get("configuration").is_some());
        assert!(canonical["limit"].get("maximum_results").is_none());
    }

    #[test]
    fn subagent_binding_freezes_the_exact_approval_contract() {
        let binding = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: SUBAGENT_CAPABILITY_ID.into(),
            configuration: json!({
                "authorityMode":"run_subagent",
                "requiresApproval":true,
            }),
            credential_bindings: Vec::new(),
            definition: None,
        }])
        .expect("subagent binding")
        .remove(0);
        assert_eq!(
            binding.limit,
            StoredFileToolLimitV1::Subagent {
                inherit_parent_tools: false,
                legacy_maximum_turns: None,
                maximum_depth: SUBAGENT_DEFAULT_MAXIMUM_DEPTH,
                maximum_children: SUBAGENT_DEFAULT_MAXIMUM_CHILDREN,
                background: false
            }
        );
        assert!(binding.requires_approval);
        assert!(binding.input_schema["properties"].get("readOnly").is_none());
        let stored = serde_json::to_value(&binding).unwrap();
        assert!(stored["limit"].get("inherit_parent_tools").is_none());
        let restored: StoredFileToolBindingV1 = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            stored,
            "old frozen authority must not change on reload"
        );
        assert!(matches!(
            freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
                options: Default::default(),
                capability_id: SUBAGENT_CAPABILITY_ID.into(),
                configuration: json!({
                    "authorityMode":"run_subagent",
                }),
                credential_bindings: Vec::new(),
                definition: None,
            }]),
            Err(WorkflowPipelineError::InvalidInput(_))
        ));
    }

    fn mcp_binding_request(definition: Option<ModelToolDefinitionV1>) -> WorkflowToolBindingV1 {
        WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: "mcp://serv.fixture/echo".into(),
            configuration: json!({"serverId":"serv.fixture","tool":"echo"}),
            credential_bindings: Vec::new(),
            definition,
        }
    }

    fn mcp_definition(server: &str, tool: &str) -> ModelToolDefinitionV1 {
        ModelToolDefinitionV1 {
            capability_id: format!("mcp://{server}/{tool}"),
            name: mcp_provider_name(server, &mcp_fallback_label(server), tool),
            description: format!("Call MCP tool '{tool}' on server '{server}'."),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
        }
    }

    #[test]
    fn mcp_binding_freezes_the_two_key_contract_with_a_digest_internal_id() {
        let binding = freeze_file_tool_bindings(&[mcp_binding_request(Some(mcp_definition(
            "serv.fixture",
            "echo",
        )))])
        .expect("mcp binding")
        .remove(0);
        assert_eq!(binding.capability_id, "mcp://serv.fixture/echo");
        assert_eq!(
            binding.provider_name,
            mcp_provider_name("serv.fixture", &mcp_fallback_label("serv.fixture"), "echo")
        );
        assert!(
            binding.requires_approval,
            "MCP tools follow the same approval policy as host tools"
        );
        assert_eq!(
            binding.limit,
            StoredFileToolLimitV1::Mcp {
                server_id: "serv.fixture".into(),
                tool_name: "echo".into(),
                schema_hash: mcp_schema_hash(&json!({
                    "type":"object",
                    "properties":{"text":{"type":"string"}},
                    "required":["text"]
                })),
            }
        );
        assert_eq!(
            binding.internal_id,
            mcp_internal_id("mcp://serv.fixture/echo")
        );
        assert!(StableId::parse(binding.internal_id.clone()).is_ok());
        assert_ne!(binding.internal_id, binding.capability_id);
    }

    #[test]
    fn mcp_binding_without_a_definition_generates_the_permissive_fallback() {
        let binding = freeze_file_tool_bindings(&[mcp_binding_request(None)])
            .expect("mcp fallback binding")
            .remove(0);
        assert_eq!(
            binding.provider_name,
            mcp_provider_name("serv.fixture", &mcp_fallback_label("serv.fixture"), "echo")
        );
        assert_eq!(
            binding.description,
            "Call MCP tool 'echo' on server 'serv.fixture'."
        );
        assert_eq!(
            binding.input_schema,
            json!({"type":"object","additionalProperties":true})
        );
        assert_eq!(
            binding.limit,
            StoredFileToolLimitV1::Mcp {
                server_id: "serv.fixture".into(),
                tool_name: "echo".into(),
                schema_hash: mcp_schema_hash(&json!({"type":"object","additionalProperties":true})),
            }
        );
    }

    #[test]
    fn mcp_binding_rejects_unknown_configuration_keys() {
        let mut request = mcp_binding_request(None);
        request.configuration = json!({"serverId":"serv.fixture","tool":"echo","extra":true});
        assert!(matches!(
            freeze_file_tool_bindings(&[request]),
            Err(WorkflowPipelineError::InvalidInput(_))
        ));
    }

    #[test]
    fn mcp_binding_rejects_capability_configuration_mismatch() {
        let mut request = mcp_binding_request(None);
        request.configuration = json!({"serverId":"serv.other","tool":"echo"});
        assert!(matches!(
            freeze_file_tool_bindings(&[request]),
            Err(WorkflowPipelineError::InvalidInput(_))
        ));
        let mut request = mcp_binding_request(None);
        request.configuration = json!({"serverId":"serv.fixture","tool":"other"});
        assert!(matches!(
            freeze_file_tool_bindings(&[request]),
            Err(WorkflowPipelineError::InvalidInput(_))
        ));
    }

    #[test]
    fn mcp_binding_rejects_a_definition_for_a_different_capability() {
        let mut definition = mcp_definition("serv.fixture", "echo");
        definition.capability_id = "mcp://serv.other/echo".into();
        let request = mcp_binding_request(Some(definition));
        assert!(matches!(
            freeze_file_tool_bindings(&[request]),
            Err(WorkflowPipelineError::InvalidInput(_))
        ));
    }
}

//! Provider-neutral contracts for one model/tool interaction loop.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ProviderError;

const INVALID_TOOL_REQUEST: &str = "provider tool request is invalid";
const INVALID_TOOL_RESPONSE: &str = "provider tool response is invalid or unsupported";

/// Dispatch bound for advisory runtime text (provider recovery and job notices).
pub const MAX_RETRY_NOTICE_BYTES: usize = 4 * 1024;
const MAX_TEXT_MESSAGES: usize = 4096;
const MAX_TEXT_CONTENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOOL_NAME_BYTES: usize = 64;
const MAX_CAPABILITY_ID_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_CALL_ID_BYTES: usize = 256;
const MAX_JSON_DEPTH: usize = 32;

/// Clamp advisory runtime text to the dispatch bound, keeping the head and
/// stating that detail was dropped.
///
/// A bound shapes what the model is told; it never fails a request and never
/// ends a turn. Producers bound their own notices (a job notice summarizes its
/// inventory), and this is the last clamp before dispatch, so no advisory text
/// can make a request structurally invalid.
#[must_use]
pub fn bound_model_notice(text: &str) -> String {
    if text.len() <= MAX_RETRY_NOTICE_BYTES {
        return text.to_owned();
    }
    const MARKER: &str = "\n… Aworkit notice truncated to fit the model request; ask for the detail again if you need it.";
    let budget = MAX_RETRY_NOTICE_BYTES.saturating_sub(MARKER.len());
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut bounded = String::with_capacity(end.saturating_add(MARKER.len()));
    bounded.push_str(&text[..end]);
    bounded.push_str(MARKER);
    bounded
}

/// One authority-bearing Aworkit capability exposed under a provider-safe name.
///
/// `capability_id` is the immutable identifier that the trusted authority path
/// understands. `name` is only the provider-facing alias and is deliberately
/// restricted to the portable OpenAI/Anthropic/Gemini naming intersection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolDefinitionV1 {
    pub capability_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Opaque provider-issued context that must be returned unchanged.
///
/// Gemini thought signatures are one example. The value is serializable for
/// crash-safe continuation but redacted from debug output and never interpreted
/// by the workflow or authority layers.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelProviderContextV1(String);

impl ModelProviderContextV1 {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ModelProviderContextV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ModelProviderContextV1([OPAQUE])")
    }
}

/// A normalized function request emitted by a model.
///
/// `call_id` is always present and is the ID Aworkit uses for correlation.
/// `provider_call_id` is absent only for legacy providers that omitted an ID;
/// it must be echoed on the wire when present. `capability_id` is resolved from
/// the frozen definition rather than trusted from model output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolCallV1 {
    pub call_id: String,
    pub provider_call_id: Option<String>,
    pub capability_id: String,
    pub name: String,
    pub arguments: Value,
    pub provider_context: Option<ModelProviderContextV1>,
}

/// One authority-settled result returned to a model on the following turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolResultV1 {
    pub call_id: String,
    pub content: Value,
    pub is_error: bool,
    /// Immutable images produced by this settled tool. Provider dispatch projects
    /// them after the complete exchange, retaining call/result adjacency.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::model_images::ImageAttachmentV1>,
}

/// Ordered assistant content retained between tool turns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelAssistantContentV1 {
    /// Provider chain of thought, replayed verbatim on the following turn.
    ///
    /// DeepSeek's thinking mode counts a turn's reasoning inside every later
    /// prompt whether or not the client sends it back. A client that omits it
    /// leaves the provider to re-insert those tokens, so the prompt the
    /// provider caches and the prompt the client believes it sent drift apart,
    /// and one cache block can be re-billed in full. Retaining the exact text
    /// keeps every prompt a deterministic extension of the previous one.
    Reasoning {
        text: String,
    },
    Text {
        text: String,
    },
    ToolCall {
        call: ModelToolCallV1,
    },
}

/// One completed assistant tool-request turn and all correlated host results.
///
/// Grouping calls and results preserves the exact alternating message shape
/// required by all three supported provider protocols, including parallel calls.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolExchangeV1 {
    pub assistant_content: Vec<ModelAssistantContentV1>,
    pub results: Vec<ModelToolResultV1>,
}

/// A stateless model turn with frozen tools and zero or more prior exchanges.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolRequestV1 {
    /// Durable user-role context at an exact boundary between tool exchanges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_messages: Vec<ModelToolContextV1>,
    /// Text and user image references in the same accepted shapes as `ModelRequestV1`.
    pub input: Value,
    /// Closed request overrides supplied by the active workflow node.
    #[serde(default)]
    pub parameters: BTreeMap<String, Value>,
    pub tools: Vec<ModelToolDefinitionV1>,
    pub exchanges: Vec<ModelToolExchangeV1>,
    /// Transient runtime context appended after completed tool exchanges. It
    /// records recovery or advisory policy without fabricating model output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_notice: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelToolContextV1 {
    pub after_exchanges: usize,
    /// Preserve the position of injected events across later Chat inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_input_messages: Option<usize>,
    /// Resolved against trusted loader history; prose cannot establish visibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_event_id: Option<String>,
    pub content: String,
    /// Omitted by legacy injected context, which always has the user role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Compact image references; bytes are materialized only at dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Value>,
}

impl ModelToolContextV1 {
    pub fn message(&self) -> Value {
        serde_json::json!({"role": self.role.as_deref().unwrap_or("user"), "content": self.content, "images": self.images})
    }
}

impl ModelToolRequestV1 {
    /// Position historical injections before provider role/image translation.
    pub fn projected_input(&self) -> Result<Value, ProviderError> {
        let mut input = self.input.clone();
        let positioned: Vec<_> = self
            .context_messages
            .iter()
            .filter(|c| c.after_input_messages.is_some())
            .collect();
        if positioned.is_empty() {
            return Ok(input);
        }
        let messages = input
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or(ProviderError::InvalidPlan)?;
        let original = std::mem::take(messages);
        if positioned
            .iter()
            .any(|c| c.after_input_messages.unwrap_or_default() > original.len())
        {
            return Err(ProviderError::InvalidPlan);
        }
        for index in 0..=original.len() {
            messages.extend(
                positioned
                    .iter()
                    .filter(|c| c.after_input_messages == Some(index))
                    .map(|c| c.message()),
            );
            if let Some(message) = original.get(index) {
                messages.push(message.clone());
            }
        }
        Ok(input)
    }

    /// The desktop context editor uses the same structural validator as dispatch.
    pub fn validate(&self) -> Result<(), ProviderError> {
        validate_context_request(self)
    }
}

/// Provider-neutral events emitted by a tool-capable model turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelToolEventV1 {
    AssistantOutput {
        text: String,
    },
    ToolCall {
        call: ModelToolCallV1,
    },
    ReasoningRaw {
        text: String,
    },
    ReasoningSummary {
        text: String,
    },
    Progress {
        text: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "crate::ModelCacheUsageV1::is_empty")]
        cache: crate::ModelCacheUsageV1,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelToolDispatchEvidenceV1 {
    pub selected_binding: String,
    pub attempted_bindings: Vec<String>,
    pub events: Vec<ModelToolEventV1>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModelInputRoleV1 {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ModelInputMessageV1 {
    pub role: ModelInputRoleV1,
    pub content: String,
    pub images: Vec<crate::model_images::ModelImageV1>,
}

pub(crate) fn normalize_model_input(
    input: &Value,
) -> Result<Vec<ModelInputMessageV1>, ProviderError> {
    normalize_messages(input, true)
}

/// Positioned messages may be assistant answers between completed exchanges.
pub(crate) fn normalize_context_message(
    input: &Value,
) -> Result<ModelInputMessageV1, ProviderError> {
    let mut messages = normalize_messages(input, false)?;
    if messages.len() != 1 {
        return Err(invalid_tool_request());
    }
    messages.pop().ok_or_else(invalid_tool_request)
}

fn normalize_messages(
    input: &Value,
    require_user_tail: bool,
) -> Result<Vec<ModelInputMessageV1>, ProviderError> {
    if let Value::String(text) = input {
        if text.is_empty() || text.len() > MAX_TEXT_CONTENT_BYTES {
            return Err(invalid_tool_request());
        }
        return Ok(vec![ModelInputMessageV1 {
            role: ModelInputRoleV1::User,
            content: text.clone(),
            images: Vec::new(),
        }]);
    }
    let entries = match input {
        Value::Array(entries) => entries.as_slice(),
        Value::Object(object) if object.contains_key("messages") => object
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(invalid_tool_request)?,
        Value::Object(object) if object.contains_key("role") && object.contains_key("content") => {
            std::slice::from_ref(input)
        }
        _ => return Err(invalid_tool_request()),
    };
    if entries.is_empty() || entries.len() > MAX_TEXT_MESSAGES {
        return Err(invalid_tool_request());
    }
    let mut messages = Vec::with_capacity(entries.len());
    let mut saw_conversation = false;
    let mut text_bytes = 0_usize;
    for entry in entries {
        let object = entry.as_object().ok_or_else(invalid_tool_request)?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "role" | "content" | "images"))
        {
            return Err(invalid_tool_request());
        }
        let role = match object.get("role").and_then(Value::as_str) {
            Some("system") if !saw_conversation => ModelInputRoleV1::System,
            Some("user") => {
                saw_conversation = true;
                ModelInputRoleV1::User
            }
            Some("assistant") => {
                saw_conversation = true;
                ModelInputRoleV1::Assistant
            }
            _ => return Err(invalid_tool_request()),
        };
        let images: Vec<crate::model_images::ModelImageV1> = object
            .get("images")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| invalid_tool_request())?
            .unwrap_or_default();
        // Every image is validated on its own. A request carries exactly the
        // images its Chat holds: there is no image count or aggregate image-byte
        // allowance here, so accumulating images never fails a node. How many
        // images a dispatch attaches is decided later, at materialization.
        for image in &images {
            image.attachment.validate()?;
        }
        if !images.is_empty() && role != ModelInputRoleV1::User {
            return Err(invalid_tool_request());
        }
        let content = object
            .get("content")
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty() || !images.is_empty())
            .ok_or_else(invalid_tool_request)?
            .to_owned();
        text_bytes = text_bytes.saturating_add(content.len());
        if text_bytes > MAX_TEXT_CONTENT_BYTES {
            return Err(invalid_tool_request());
        }
        messages.push(ModelInputMessageV1 {
            role,
            content,
            images,
        });
    }
    if !saw_conversation
        || (require_user_tail
            && messages.last().map(|message| message.role) != Some(ModelInputRoleV1::User))
    {
        return Err(invalid_tool_request());
    }
    Ok(messages)
}

pub(crate) fn validate_tool_request(request: &ModelToolRequestV1) -> Result<(), ProviderError> {
    // An automatic-context-only child still uses the shared turn protocol.
    // Empty definitions grant no callable authority; exchange/response validation
    // continues to reject every undeclared tool call.
    validate_context_request(request)
}

fn validate_context_request(request: &ModelToolRequestV1) -> Result<(), ProviderError> {
    let mut images = normalize_model_input(&request.input)?
        .into_iter()
        .flat_map(|m| m.images.into_iter().map(|image| image.attachment))
        .collect::<Vec<_>>();
    let mut compact_contexts = Vec::new();
    for context in &request.context_messages {
        if !matches!(context.role.as_deref(), None | Some("user" | "assistant")) {
            return Err(invalid_tool_request());
        }
        let references = normalize_context_message(&context.message())?
            .images
            .into_iter()
            .map(|image| image.attachment)
            .collect::<Vec<_>>();
        // Provider adapters validate again after image materialization. Image
        // bytes have their own bound and must not consume the text-only budget.
        compact_contexts.push(ModelToolContextV1 {
            after_exchanges: context.after_exchanges,
            after_input_messages: context.after_input_messages,
            instruction_event_id: context.instruction_event_id.clone(),
            content: context.content.clone(),
            role: context.role.clone(),
            images: references
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| invalid_tool_request())?,
        });
        images.extend(references);
    }
    images.extend(
        request
            .exchanges
            .iter()
            .flat_map(|e| &e.results)
            .flat_map(|r| r.images.clone()),
    );
    // Image structure is per-image here; the provider's per-request image
    // budget belongs to dispatch, which fits the dispatch copy and reports the
    // omission to the model instead of failing the node.
    for image in &images {
        image.validate()?;
    }
    request.projected_input()?;
    if request.context_messages.iter().any(|message| {
        message.after_exchanges > request.exchanges.len()
            || (message.content.is_empty() && message.images.is_empty())
    }) || serde_json::to_vec(&compact_contexts)
        .map_err(|_| invalid_tool_request())?
        .len()
        > MAX_TEXT_CONTENT_BYTES
    {
        return Err(invalid_tool_request());
    }
    if request.retry_notice.as_ref().is_some_and(|notice| {
        notice.is_empty() || notice.len() > MAX_RETRY_NOTICE_BYTES || notice.contains('\0')
    }) {
        return Err(invalid_tool_request());
    }

    // Check each definition and identity. The gateway also checks the total
    // request size, so a large catalog needs no separate count limit here.
    let mut names = BTreeSet::new();
    let mut capabilities = BTreeSet::new();
    for tool in &request.tools {
        if !valid_tool_name(&tool.name)
            || !valid_identifier(&tool.capability_id, MAX_CAPABILITY_ID_BYTES)
            || tool.description.is_empty()
            || tool.description.len() > MAX_DESCRIPTION_BYTES
            || tool.description.contains('\0')
            || !tool.input_schema.is_object()
            || tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
            || serialized_len(&tool.input_schema)? > MAX_SCHEMA_BYTES
            || json_depth(&tool.input_schema, 0) > MAX_JSON_DEPTH
            || !names.insert(tool.name.as_str())
            || !capabilities.insert(tool.capability_id.as_str())
        {
            return Err(invalid_tool_request());
        }
    }

    let definitions = request
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool.capability_id.as_str()))
        .collect::<BTreeMap<_, _>>();
    for exchange in &request.exchanges {
        // A text-only recovery request still carries previously settled calls
        // and their results. Only the current catalog authorizes new calls.
        validate_exchange(exchange, (!definitions.is_empty()).then_some(&definitions))?;
    }
    Ok(())
}

fn validate_exchange(
    exchange: &ModelToolExchangeV1,
    definitions: Option<&BTreeMap<&str, &str>>,
) -> Result<(), ProviderError> {
    let calls = exchange
        .assistant_content
        .iter()
        .filter_map(|content| match content {
            ModelAssistantContentV1::ToolCall { call } => Some(call),
            ModelAssistantContentV1::Text { .. } | ModelAssistantContentV1::Reasoning { .. } => {
                None
            }
        })
        .collect::<Vec<_>>();
    // A runtime completion barrier may retain a text-only attempted response
    // before asking the provider to resolve asynchronous work. No tool results
    // may be invented for that turn; real calls still require exact pairing.
    if exchange.assistant_content.is_empty() || exchange.results.len() != calls.len() {
        return Err(invalid_tool_request());
    }

    let mut call_ids = BTreeSet::new();
    for content in &exchange.assistant_content {
        match content {
            ModelAssistantContentV1::Text { text } if text.is_empty() || text.contains('\0') => {
                return Err(invalid_tool_request());
            }
            ModelAssistantContentV1::Text { .. } => {}
            // Replayed chain of thought is provider-authored text. It is
            // replayed verbatim, including a provider's own empty fragment.
            ModelAssistantContentV1::Reasoning { text } if text.contains('\0') => {
                return Err(invalid_tool_request());
            }
            ModelAssistantContentV1::Reasoning { .. } => {}
            ModelAssistantContentV1::ToolCall { call } => {
                validate_call(call, definitions)?;
                if !call_ids.insert(call.call_id.as_str()) {
                    return Err(invalid_tool_request());
                }
            }
        }
    }

    let mut result_ids = BTreeSet::new();
    for result in &exchange.results {
        if !call_ids.contains(result.call_id.as_str())
            || !result_ids.insert(result.call_id.as_str())
            || json_depth(&result.content, 0) > MAX_JSON_DEPTH
        {
            return Err(invalid_tool_request());
        }
    }
    if result_ids != call_ids {
        return Err(invalid_tool_request());
    }
    Ok(())
}

fn validate_call(
    call: &ModelToolCallV1,
    definitions: Option<&BTreeMap<&str, &str>>,
) -> Result<(), ProviderError> {
    if !valid_identifier(&call.call_id, MAX_CALL_ID_BYTES)
        || call
            .provider_call_id
            .as_deref()
            .is_some_and(|id| !valid_identifier(id, MAX_CALL_ID_BYTES))
        || !valid_tool_name(&call.name)
        || !valid_identifier(&call.capability_id, MAX_CAPABILITY_ID_BYTES)
        || definitions.is_some_and(|definitions| {
            definitions.get(call.name.as_str()).copied() != Some(call.capability_id.as_str())
        })
        || !call.arguments.is_object()
        || json_depth(&call.arguments, 0) > MAX_JSON_DEPTH
        || call
            .provider_context
            .as_ref()
            .is_some_and(|context| context.as_str().is_empty())
    {
        return Err(invalid_tool_request());
    }
    Ok(())
}

pub(crate) fn normalize_tool_call(
    tools: &[ModelToolDefinitionV1],
    provider_call_id: Option<String>,
    name: String,
    arguments: Value,
    provider_context: Option<String>,
    ordinal: usize,
    provider_namespace: &str,
) -> Result<ModelToolCallV1, ProviderError> {
    let definition =
        tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or(ProviderError::InvalidToolCall(
                "tool name is absent from the offered catalog",
            ))?;
    if !arguments.is_object() || json_depth(&arguments, 0) > MAX_JSON_DEPTH {
        return Err(ProviderError::InvalidToolCall(
            "arguments must be a JSON object within the supported nesting depth",
        ));
    }
    if provider_call_id
        .as_deref()
        .is_some_and(|id| !valid_identifier(id, MAX_CALL_ID_BYTES))
        || provider_context
            .as_ref()
            .is_some_and(|context| context.is_empty())
    {
        return Err(ProviderError::InvalidToolCall(
            "invalid call identifier or provider metadata",
        ));
    }
    let call_id = provider_call_id.clone().unwrap_or_else(|| {
        let mut digest = Sha256::new();
        digest.update(provider_namespace.as_bytes());
        digest.update([0]);
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(ordinal.to_be_bytes());
        if let Ok(arguments) = serde_json::to_vec(&arguments) {
            digest.update(arguments);
        }
        format!("generated-{}", hex_lower(&digest.finalize()[..16]))
    });
    Ok(ModelToolCallV1 {
        call_id,
        provider_call_id,
        capability_id: definition.capability_id.clone(),
        name,
        arguments,
        provider_context: provider_context.map(ModelProviderContextV1::new),
    })
}

pub(crate) fn validate_tool_events(
    request: &ModelToolRequestV1,
    events: &[ModelToolEventV1],
) -> Result<(), ProviderError> {
    if events
        .iter()
        .filter(|event| matches!(event, ModelToolEventV1::Usage { .. }))
        .count()
        != 1
    {
        return Err(ProviderError::MissingOrDuplicateUsage);
    }
    let definitions = request
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool.capability_id.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut calls = BTreeSet::new();
    let mut has_content = false;
    for event in events {
        match event {
            ModelToolEventV1::AssistantOutput { text }
            | ModelToolEventV1::ReasoningRaw { text }
            | ModelToolEventV1::ReasoningSummary { text }
            | ModelToolEventV1::Progress { text } => {
                if text.is_empty() || text.contains('\0') {
                    return Err(invalid_tool_response());
                }
                has_content = true;
            }
            ModelToolEventV1::ToolCall { call } => {
                validate_call(call, Some(&definitions)).map_err(|_| invalid_tool_response())?;
                if !calls.insert(call.call_id.as_str()) {
                    return Err(invalid_tool_response());
                }
                has_content = true;
            }
            ModelToolEventV1::Usage { .. } => {}
        }
    }
    if !has_content {
        return Err(invalid_tool_response());
    }
    Ok(())
}

pub(crate) fn tool_event_bytes(event: &ModelToolEventV1) -> usize {
    match event {
        ModelToolEventV1::AssistantOutput { text }
        | ModelToolEventV1::ReasoningRaw { text }
        | ModelToolEventV1::ReasoningSummary { text }
        | ModelToolEventV1::Progress { text } => text.len(),
        ModelToolEventV1::ToolCall { call } => {
            serde_json::to_vec(call).map_or(usize::MAX, |v| v.len())
        }
        ModelToolEventV1::Usage { .. } => 0,
    }
}

pub(crate) fn result_text(
    result: &ModelToolResultV1,
    capability_id: &str,
) -> Result<String, ProviderError> {
    // The skill renderer already owns the reference tool's literal Error: text.
    if result.is_error && capability_id != "tool.skill" {
        return serde_json::to_string(&serde_json::json!({"error": result.content}))
            .map_err(|_| invalid_tool_request());
    }
    match &result.content {
        Value::String(text) => Ok(text.clone()),
        value => serde_json::to_string(value).map_err(|_| invalid_tool_request()),
    }
}

/// Whether a model-facing tool name satisfies the provider contract: a non-empty
/// name of at most [`MAX_TOOL_NAME_BYTES`] bytes drawn from `[A-Za-z0-9_-]`.
///
/// A capability whose model-facing name is generated from configuration — rather
/// than compiled in — must build it through a sanitiser and can assert this rule
/// directly. A display name is not a provider name: spaces, parentheses and
/// punctuation belong to the UI, and handing one to a provider makes every
/// request that carries it invalid.
pub fn provider_name_is_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOOL_NAME_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_tool_name(value: &str) -> bool {
    provider_name_is_valid(value)
}

fn valid_identifier(value: &str, maximum: usize) -> bool {
    !value.is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
}

fn serialized_len(value: &Value) -> Result<usize, ProviderError> {
    serde_json::to_vec(value)
        .map(|value| value.len())
        .map_err(|_| invalid_tool_request())
}

fn invalid_tool_request() -> ProviderError {
    ProviderError::Failed(INVALID_TOOL_REQUEST.to_owned())
}

fn invalid_tool_response() -> ProviderError {
    ProviderError::Failed(INVALID_TOOL_RESPONSE.to_owned())
}

fn json_depth(value: &Value, depth: usize) -> usize {
    let mut maximum = depth;
    let mut pending = vec![(value, depth)];
    while let Some((value, current)) = pending.pop() {
        maximum = maximum.max(current);
        let child_depth = current.saturating_add(1);
        match value {
            Value::Array(values) => {
                pending.extend(values.iter().map(|value| (value, child_depth)));
            }
            Value::Object(values) => {
                pending.extend(values.values().map(|value| (value, child_depth)));
            }
            _ => {}
        }
    }
    maximum
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    value
}

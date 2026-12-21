//! Anthropic Messages client-tool wire mapping.

use serde_json::{Map, Value, json};

use crate::{
    ModelAssistantContentV1, ModelToolDefinitionV1, ModelToolEventV1, ModelToolRequestV1,
    ProviderError,
    model_tools::{ModelInputRoleV1, normalize_model_input, normalize_tool_call, result_text},
};

pub(crate) fn anthropic_tool_request(
    model: &str,
    maximum_output_tokens: u32,
    request: &ModelToolRequestV1,
) -> Result<Value, ProviderError> {
    let base = normalize_model_input(&request.projected_input()?)?;
    let system = base
        .iter()
        .filter(|message| message.role == ModelInputRoleV1::System)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut messages = base
        .into_iter()
        .filter(|message| message.role != ModelInputRoleV1::System)
        .map(|message| {
            Ok(json!({
                "role": match message.role {
                    ModelInputRoleV1::User => "user",
                    ModelInputRoleV1::Assistant => "assistant",
                    ModelInputRoleV1::System => unreachable!("system messages were filtered"),
                },
                "content": crate::model_images::image_content(&message.content, &message.images, "anthropic")?,
            }))
        })
        .collect::<Result<Vec<_>, ProviderError>>()?;

    for (index, exchange) in request.exchanges.iter().enumerate() {
        for context in request
            .context_messages
            .iter()
            .filter(|c| c.after_input_messages.is_none() && c.after_exchanges == index)
        {
            messages.push(super::context_message(context, "anthropic")?);
        }
        let assistant = exchange
            .assistant_content
            .iter()
            .map(|content| match content {
                ModelAssistantContentV1::Text { text } => Ok(Some(json!({
                    "type": "text",
                    "text": text,
                }))),
                ModelAssistantContentV1::ToolCall { call } => {
                    if call.provider_call_id.as_deref() != Some(call.call_id.as_str())
                        || call.provider_context.is_some()
                    {
                        return Err(invalid_request());
                    }
                    Ok(Some(json!({
                        "type": "tool_use",
                        "id": call.call_id,
                        "name": call.name,
                        "input": call.arguments,
                    })))
                }
                // Retained chain of thought is DeepSeek-specific text. This
                // protocol carries thinking only as a provider-signed block,
                // which a replay cannot forge, so the part is not sent.
                ModelAssistantContentV1::Reasoning { .. } => Ok(None),
            })
            .collect::<Result<Vec<_>, ProviderError>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        messages.push(json!({"role":"assistant","content":assistant}));

        let results = exchange
            .results
            .iter()
            .map(|result| {
                let call = exchange
                    .assistant_content
                    .iter()
                    .find_map(|content| match content {
                        ModelAssistantContentV1::ToolCall { call }
                            if call.call_id == result.call_id =>
                        {
                            Some(call)
                        }
                        _ => None,
                    })
                    .ok_or_else(invalid_request)?;
                Ok(json!({
                    "type": "tool_result",
                    "tool_use_id": call.call_id,
                    "content": result_text(result, &call.capability_id)?,
                    "is_error": result.is_error,
                }))
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        if !results.is_empty() {
            messages.push(json!({"role":"user","content":results}));
        }
    }
    for context in request.context_messages.iter().filter(|c| {
        c.after_input_messages.is_none() && c.after_exchanges == request.exchanges.len()
    }) {
        messages.push(super::context_message(context, "anthropic")?);
    }
    if let Some(notice) = &request.retry_notice {
        messages.push(json!({"role":"user","content":notice}));
    }

    let tools = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": super::provider_tool_schema(&tool.input_schema),
            })
        })
        .collect::<Vec<_>>();
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert(
        "max_tokens".to_owned(),
        Value::from(
            request
                .parameters
                .get("maxOutputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(maximum_output_tokens as u64),
        ),
    );
    body.insert("messages".to_owned(), Value::Array(messages));
    if !tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(tools));
        body.insert("tool_choice".to_owned(), json!({"type":"auto"}));
    }
    body.insert("stream".to_owned(), Value::Bool(false));
    if !system.is_empty() {
        body.insert("system".to_owned(), Value::String(system));
    }
    Ok(Value::Object(body))
}

pub(crate) fn normalize_anthropic_tool_response(
    response: Value,
    tools: &[ModelToolDefinitionV1],
    provider_namespace: &str,
) -> Result<Vec<ModelToolEventV1>, ProviderError> {
    let object = response.as_object().ok_or_else(invalid_response)?;
    let stop_reason = object
        .get("stop_reason")
        .and_then(Value::as_str)
        .ok_or_else(invalid_response)?;
    let blocks = object
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| !blocks.is_empty())
        .ok_or_else(invalid_response)?;
    let mut events = Vec::new();
    let mut call_count = 0_usize;
    for block in blocks {
        let block = block.as_object().ok_or_else(invalid_response)?;
        match block.get("type").and_then(Value::as_str) {
            Some("text") => events.push(ModelToolEventV1::AssistantOutput {
                text: required_string(block, "text")?,
            }),
            Some("tool_use") => {
                let id = required_string(block, "id")?;
                let name = required_string(block, "name")?;
                let arguments = block.get("input").cloned().ok_or_else(invalid_response)?;
                let call = normalize_tool_call(
                    tools,
                    Some(id),
                    name,
                    arguments,
                    None,
                    call_count,
                    provider_namespace,
                )
                .map_err(|_| invalid_response())?;
                call_count = call_count.saturating_add(1);
                events.push(ModelToolEventV1::ToolCall { call });
            }
            _ => return Err(invalid_response()),
        }
    }
    if (call_count > 0 && stop_reason != "tool_use")
        || (call_count == 0 && !matches!(stop_reason, "end_turn" | "stop_sequence"))
    {
        return Err(invalid_response());
    }

    let usage = object
        .get("usage")
        .and_then(Value::as_object)
        .ok_or_else(invalid_response)?;
    let cache_creation = optional_u64(usage, "cache_creation_input_tokens")?;
    let cache_read = optional_u64(usage, "cache_read_input_tokens")?;
    let input_tokens = required_u64(usage, "input_tokens")?
        .checked_add(cache_creation)
        .and_then(|total| total.checked_add(cache_read))
        .ok_or_else(invalid_response)?;
    events.push(ModelToolEventV1::Usage {
        input_tokens,
        output_tokens: required_u64(usage, "output_tokens")?,
        cache: Default::default(),
    });
    Ok(events)
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, ProviderError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(invalid_response)
}

fn required_u64(object: &Map<String, Value>, key: &str) -> Result<u64, ProviderError> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(invalid_response)
}

fn optional_u64(object: &Map<String, Value>, key: &str) -> Result<u64, ProviderError> {
    object
        .get(key)
        .map_or(Ok(0), |value| value.as_u64().ok_or_else(invalid_response))
}

fn invalid_request() -> ProviderError {
    ProviderError::Failed("Anthropic tool request is invalid".to_owned())
}

fn invalid_response() -> ProviderError {
    ProviderError::Failed("Anthropic tool response is incomplete or unsupported".to_owned())
}

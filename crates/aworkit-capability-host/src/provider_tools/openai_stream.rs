//! Bounded OpenAI-compatible Server-Sent Event normalization.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead},
};

use serde_json::{Map, Value};

use crate::{
    CancellationToken, ModelToolDefinitionV1, ModelToolEventV1, ProviderError,
    model_tools::normalize_tool_call,
};

#[derive(Default)]
struct PendingToolCall {
    provider_call_id: String,
    name: String,
    arguments: String,
    announced: bool,
}

#[derive(Default)]
struct StreamState {
    calls: BTreeMap<usize, PendingToolCall>,
    finish_reason: Option<String>,
    usage_seen: bool,
    done: bool,
}

/// Consumes one bounded Chat Completions SSE response and emits normalized
/// chunks immediately. Tool calls are emitted only after their streamed JSON
/// arguments are complete and validated.
pub(crate) fn consume_openai_stream<R: BufRead>(
    mut reader: R,
    maximum_response_bytes: usize,
    tools: &[ModelToolDefinitionV1],
    provider_namespace: &str,
    cancellation: &CancellationToken,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let mut total_bytes = 0_usize;
    let mut line = String::new();
    let mut data = Vec::new();
    let mut state = StreamState::default();
    let mut keepalive_reported = false;
    loop {
        if cancellation.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        line.clear();
        let read = reader.read_line(&mut line).map_err(|error| {
            if cancellation.is_cancelled() {
                ProviderError::Cancelled
            } else {
                map_read_error(error)
            }
        })?;
        total_bytes = total_bytes.saturating_add(read);
        if total_bytes > maximum_response_bytes {
            return Err(invalid_stream("response exceeded the size bound"));
        }
        if read == 0 {
            if !data.is_empty() {
                process_event(
                    &data.join("\n"),
                    tools,
                    provider_namespace,
                    &mut state,
                    emit,
                )?;
            }
            break;
        }
        let field = line.trim_end_matches(['\r', '\n']);
        if field.is_empty() {
            if !data.is_empty() {
                process_event(
                    &data.join("\n"),
                    tools,
                    provider_namespace,
                    &mut state,
                    emit,
                )?;
                data.clear();
                // The terminal marker completes SSE; waiting for socket EOF
                // can turn an already-complete response into a transport error.
                if state.done {
                    break;
                }
            }
        } else if let Some(value) = field.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value).to_owned());
        } else if field.starts_with(':') {
            // Providers can queue a request while sending only SSE keepalives.
            // Surface that evidence once without copying untrusted comment text
            // or turning a long queue into an unbounded stream of status cards.
            if !keepalive_reported {
                emit(ModelToolEventV1::Progress {
                    text: "Provider connection is active; waiting for its response.\n".into(),
                })?;
                keepalive_reported = true;
            }
        } else if !field.starts_with("event:")
            && !field.starts_with("id:")
            && !field.starts_with("retry:")
        {
            return Err(invalid_stream("contained an unsupported SSE field"));
        }
    }
    if !state.done {
        return Err(ProviderError::StreamInterrupted);
    }
    if !state.usage_seen || state.finish_reason.is_none() {
        return Err(invalid_stream(
            "ended before terminal usage and finish evidence",
        ));
    }
    Ok(())
}

fn process_event(
    data: &str,
    tools: &[ModelToolDefinitionV1],
    provider_namespace: &str,
    state: &mut StreamState,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    if state.done {
        return Err(invalid_stream("continued after the terminal marker"));
    }
    if data == "[DONE]" {
        finalize_calls(tools, provider_namespace, state, emit)?;
        state.done = true;
        return Ok(());
    }
    let chunk: Value =
        serde_json::from_str(data).map_err(|_| invalid_stream("contained invalid JSON"))?;
    let object = chunk
        .as_object()
        .ok_or_else(|| invalid_stream("chunk was not an object"))?;
    consume_usage(object, state, emit)?;
    let choices = object
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_stream("chunk omitted choices"))?;
    if choices.is_empty() {
        return Ok(());
    }
    if choices.len() != 1 {
        return Err(invalid_stream("returned multiple choices"));
    }
    let choice = choices[0]
        .as_object()
        .ok_or_else(|| invalid_stream("choice was not an object"))?;
    if choice.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
        return Err(invalid_stream("returned an unexpected choice index"));
    }
    let delta = choice
        .get("delta")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_stream("choice omitted its delta"))?;
    emit_reasoning(delta, emit)?;
    emit_text(
        delta,
        "content",
        |text| ModelToolEventV1::AssistantOutput { text },
        emit,
    )?;
    consume_tool_deltas(delta, state, emit)?;
    match choice.get("finish_reason") {
        None | Some(Value::Null) => {}
        Some(Value::String(reason)) if !reason.is_empty() => {
            if state.finish_reason.replace(reason.clone()).is_some() {
                return Err(invalid_stream("contained duplicate finish evidence"));
            }
        }
        Some(_) => return Err(invalid_stream("contained an invalid finish reason")),
    }
    Ok(())
}

fn emit_reasoning(
    delta: &Map<String, Value>,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    // OpenAI-compatible servers currently use both spellings. vLLM's Qwen 3
    // parser emits `reasoning`, while several other adapters expose
    // `reasoning_content`. Validate both and prefer the established field if a
    // server redundantly returns both in one delta.
    let reasoning_content = optional_text(delta, "reasoning_content")?;
    let reasoning = optional_text(delta, "reasoning")?;
    if let Some(text) = reasoning_content.or(reasoning) {
        emit(ModelToolEventV1::ReasoningRaw { text })?;
    }
    Ok(())
}

fn optional_text(delta: &Map<String, Value>, key: &str) -> Result<Option<String>, ProviderError> {
    match delta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_stream("contained invalid text content")),
    }
}

fn emit_text(
    delta: &Map<String, Value>,
    key: &str,
    event: impl FnOnce(String) -> ModelToolEventV1,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    match delta.get(key) {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(text)) if text.is_empty() => Ok(()),
        Some(Value::String(text)) => emit(event(text.clone())),
        Some(_) => Err(invalid_stream("contained invalid text content")),
    }
}

fn consume_tool_deltas(
    delta: &Map<String, Value>,
    state: &mut StreamState,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let Some(value) = delta.get("tool_calls") else {
        return Ok(());
    };
    // Qwen and other OpenAI-compatible servers serialize the optional delta
    // field as null on ordinary reasoning/text chunks. This is equivalent to
    // omitting the field and must not be treated as a malformed tool call.
    if value.is_null() {
        return Ok(());
    }
    let calls = value.as_array().ok_or(ProviderError::InvalidToolCall(
        "tool_calls must be an array",
    ))?;
    for call in calls {
        let call = call.as_object().ok_or(ProviderError::InvalidToolCall(
            "tool-call delta must be an object",
        ))?;
        let index = call
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(ProviderError::InvalidToolCall(
                "tool-call delta has no valid index",
            ))?;
        let pending = state.calls.entry(index).or_default();
        append_optional_string(call, "id", &mut pending.provider_call_id)?;
        if let Some(kind) = call.get("type")
            && kind != "function"
        {
            return Err(ProviderError::InvalidToolCall("tool type must be function"));
        }
        if let Some(function) = call.get("function") {
            let function = function.as_object().ok_or(ProviderError::InvalidToolCall(
                "function delta must be an object",
            ))?;
            append_optional_string(function, "name", &mut pending.name)?;
            append_optional_string(function, "arguments", &mut pending.arguments)?;
        }
        if !pending.announced {
            pending.announced = true;
            emit(ModelToolEventV1::Progress {
                text: "Model is preparing a tool call…".to_owned(),
            })?;
        }
    }
    Ok(())
}

fn append_optional_string(
    object: &Map<String, Value>,
    key: &str,
    target: &mut String,
) -> Result<(), ProviderError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(value)) => {
            target.push_str(value);
            Ok(())
        }
        Some(_) => Err(ProviderError::InvalidToolCall(
            "tool-call fields must be strings",
        )),
    }
}

fn consume_usage(
    object: &Map<String, Value>,
    state: &mut StreamState,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let Some(usage) = object.get("usage") else {
        return Ok(());
    };
    if usage.is_null() {
        return Ok(());
    }
    if state.usage_seen {
        return Err(invalid_stream("contained duplicate usage"));
    }
    let usage = usage
        .as_object()
        .ok_or_else(|| invalid_stream("contained invalid usage"))?;
    state.usage_seen = true;
    emit(ModelToolEventV1::Usage {
        input_tokens: required_u64(usage, "prompt_tokens")?,
        output_tokens: required_u64(usage, "completion_tokens")?,
        cache: crate::ModelCacheUsageV1::from_openai(usage),
    })
}

fn finalize_calls(
    tools: &[ModelToolDefinitionV1],
    provider_namespace: &str,
    state: &mut StreamState,
    emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let finish_reason = state
        .finish_reason
        .as_deref()
        .ok_or_else(|| invalid_stream("omitted its finish reason"))?;
    if state.calls.is_empty() {
        if finish_reason == "tool_calls" {
            return Err(ProviderError::InvalidToolCall(
                "stream ended with tool_calls but contained no structured calls",
            ));
        }
        // A text answer is complete on `stop`. `length` means the provider hit
        // the output bound: the partial answer is real content, and an output
        // bound must never be reported as a failed request. Anything else is
        // still refused as a protocol violation.
        if !matches!(finish_reason, "stop" | "length") {
            return Err(invalid_stream("finished without a supported stop reason"));
        }
        return Ok(());
    }
    if tools.is_empty() {
        return Err(ProviderError::InvalidToolCall("no tools were offered"));
    }
    if finish_reason != "tool_calls" {
        return Err(ProviderError::InvalidToolCall(
            "calls conflicted with the finish reason",
        ));
    }
    // Validate the whole batch before exposing any call as requested.
    let mut calls = Vec::with_capacity(state.calls.len());
    let mut ids = BTreeSet::new();
    for (ordinal, (_, pending)) in std::mem::take(&mut state.calls).into_iter().enumerate() {
        if pending.name.is_empty() {
            return Err(ProviderError::InvalidToolCall("missing function name"));
        }
        if pending.provider_call_id.is_empty() {
            return Err(ProviderError::InvalidToolCall("missing call identifier"));
        }
        if !ids.insert(pending.provider_call_id.clone()) {
            return Err(ProviderError::InvalidToolCall("duplicate call identifier"));
        }
        let arguments = serde_json::from_str::<Value>(&pending.arguments).map_err(|_| {
            ProviderError::InvalidToolCall("function arguments are missing or invalid JSON")
        })?;
        let call = normalize_tool_call(
            tools,
            Some(pending.provider_call_id),
            pending.name,
            arguments,
            None,
            ordinal,
            provider_namespace,
        )?;
        calls.push(call);
    }
    for call in calls {
        emit(ModelToolEventV1::ToolCall { call })?;
    }
    Ok(())
}

fn required_u64(object: &Map<String, Value>, key: &str) -> Result<u64, ProviderError> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_stream("usage was incomplete"))
}

fn invalid_stream(reason: &str) -> ProviderError {
    ProviderError::Failed(format!("OpenAI stream {reason}"))
}

fn map_read_error(error: io::Error) -> ProviderError {
    let timeout = matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) || error
        .get_ref()
        .and_then(|source| source.downcast_ref::<reqwest::Error>())
        .is_some_and(reqwest::Error::is_timeout);
    if timeout {
        ProviderError::RequestTimedOut
    } else if error.kind() == io::ErrorKind::InvalidData {
        invalid_stream("contained invalid text encoding")
    } else {
        ProviderError::StreamInterrupted
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufRead, Read};

    use serde_json::json;

    use super::*;

    fn reasoning_from(delta: Value) -> Vec<String> {
        let mut state = StreamState::default();
        let mut events = Vec::new();
        process_event(
            &json!({
                "choices": [{
                    "index": 0,
                    "delta": delta,
                    "finish_reason": null
                }]
            })
            .to_string(),
            &[],
            "openai.fixture",
            &mut state,
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect("reasoning delta");
        events
            .into_iter()
            .filter_map(|event| match event {
                ModelToolEventV1::ReasoningRaw { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn accepts_vllm_qwen_reasoning_alias() {
        assert_eq!(
            reasoning_from(json!({"reasoning": "inspect the repository"})),
            ["inspect the repository"]
        );
    }

    #[test]
    fn prefers_reasoning_content_when_both_aliases_are_present() {
        assert_eq!(
            reasoning_from(json!({
                "reasoning_content": "canonical chunk",
                "reasoning": "duplicate chunk"
            })),
            ["canonical chunk"]
        );
    }

    struct TimedOutReader;

    #[test]
    fn malformed_call_batch_reports_the_bad_field_before_emitting_any_call() {
        let mut state = StreamState {
            finish_reason: Some("tool_calls".into()),
            calls: BTreeMap::from([
                (
                    0,
                    PendingToolCall {
                        provider_call_id: "call_valid".into(),
                        name: "read".into(),
                        arguments: "{}".into(),
                        ..PendingToolCall::default()
                    },
                ),
                (
                    1,
                    PendingToolCall {
                        provider_call_id: "call_broken".into(),
                        name: "read".into(),
                        arguments: "{".into(),
                        ..PendingToolCall::default()
                    },
                ),
            ]),
            ..StreamState::default()
        };
        let tools = [ModelToolDefinitionV1 {
            name: "read".into(),
            capability_id: "tool.read".into(),
            description: "Read".into(),
            input_schema: json!({"type":"object"}),
        }];
        let error = finalize_calls(&tools, "fixture", &mut state, &mut |_| {
            panic!("a rejected batch must never emit a tool call")
        })
        .expect_err("invalid JSON");
        assert_eq!(
            error,
            ProviderError::InvalidToolCall("function arguments are missing or invalid JSON")
        );
    }

    #[test]
    fn keepalives_report_waiting_once_and_do_not_prevent_completion() {
        let stream = concat!(
            ": keep-alive\n\n: private provider comment\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Ready\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        let mut events = Vec::new();
        consume_openai_stream(
            io::Cursor::new(stream),
            4096,
            &[],
            "openai.fixture",
            &CancellationToken::default(),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect("keepalive stream completes");
        let progress = events
            .iter()
            .filter_map(|event| match event {
                ModelToolEventV1::Progress { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            progress,
            ["Provider connection is active; waiting for its response.\n"]
        );
        assert!(events.iter().any(|event| matches!(event,
            ModelToolEventV1::AssistantOutput { text } if text == "Ready")));
    }

    #[test]
    fn an_output_bound_stop_reason_is_content_not_a_failure() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Partial\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":4096,\"total_tokens\":4097}}\n\n",
            "data: [DONE]\n\n",
        );
        let mut events = Vec::new();
        consume_openai_stream(
            io::Cursor::new(stream),
            4096,
            &[],
            "openai.fixture",
            &CancellationToken::default(),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect("a truncated bounded answer still completes");
        assert!(events.iter().any(|event| matches!(event,
            ModelToolEventV1::AssistantOutput { text } if text == "Partial")));
    }

    #[test]
    fn an_unknown_stop_reason_is_still_refused() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        let error = consume_openai_stream(
            io::Cursor::new(stream),
            4096,
            &[],
            "openai.fixture",
            &CancellationToken::default(),
            &mut |_event| Ok(()),
        )
        .expect_err("an unknown terminal reason stays a protocol error");
        assert!(error.to_string().contains("stop reason"));
    }

    impl Read for TimedOutReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "fixture timeout"))
        }
    }

    impl BufRead for TimedOutReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "fixture timeout"))
        }

        fn consume(&mut self, _amount: usize) {}
    }

    #[test]
    fn preserves_stream_read_timeouts_as_a_typed_provider_error() {
        let error = consume_openai_stream(
            TimedOutReader,
            1024,
            &[],
            "openai.fixture",
            &CancellationToken::default(),
            &mut |_| Ok(()),
        )
        .expect_err("timeout must be preserved");
        assert_eq!(error, ProviderError::RequestTimedOut);
    }
}

//! OpenAI-compatible provider transport with explicit resource bounds.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufReader, Read};
use std::sync::Mutex;
use std::time::Duration;

use reqwest::header::{ACCEPT, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::{
    CancellationToken, ModelEventV1, ModelRequestV1, ModelToolEventV1, ModelToolRequestV1,
    ProviderAcceptanceV1, ProviderEnginePortV1, ProviderError,
    model_tools::validate_tool_request,
    provider_tools::{
        OpenAiRequestParametersV1, consume_openai_stream, openai_tool_request_body,
        prompt_first_body,
    },
    provider_transport::{BoundedJsonError, ProviderResponse},
};

const MAX_IDENTITY_BYTES: usize = 256;
const MAX_MODEL_BYTES: usize = 256;
const MAX_API_KEY_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Network and response limits for one OpenAI-compatible provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenAiCompatibleLimitsV1 {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    /// Maximum response size, or `usize::MAX` for no application byte ceiling.
    pub maximum_response_bytes: usize,
}

impl Default for OpenAiCompatibleLimitsV1 {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(300),
            maximum_response_bytes: 1024 * 1024,
        }
    }
}

impl OpenAiCompatibleLimitsV1 {
    fn validate(self) -> Result<Self, OpenAiCompatibleProviderError> {
        if self.connect_timeout.is_zero()
            || self.connect_timeout > MAX_CONNECT_TIMEOUT
            || self.request_timeout.is_zero()
            || self.request_timeout > MAX_REQUEST_TIMEOUT
            || self.maximum_response_bytes == 0
            || (self.maximum_response_bytes != usize::MAX
                && self.maximum_response_bytes > MAX_RESPONSE_BYTES)
        {
            return Err(OpenAiCompatibleProviderError::InvalidLimits);
        }
        Ok(self)
    }
}

/// Validated immutable configuration for an OpenAI-compatible provider.
///
/// The API key is private, zeroized on drop, and deliberately excluded from
/// serialization and debug output. Reconstruct the provider when credentials
/// or endpoint settings change.
pub struct OpenAiCompatibleProviderConfig {
    binding_id: String,
    version_hash: String,
    base_url: Url,
    model: String,
    api_key: Option<Zeroizing<String>>,
    limits: OpenAiCompatibleLimitsV1,
    request_parameters: OpenAiRequestParametersV1,
}

impl OpenAiCompatibleProviderConfig {
    pub fn new(
        binding_id: impl Into<String>,
        version_hash: impl Into<String>,
        base_url: impl AsRef<str>,
        model: impl Into<String>,
        api_key: Option<String>,
        limits: OpenAiCompatibleLimitsV1,
    ) -> Result<Self, OpenAiCompatibleProviderError> {
        let binding_id = binding_id.into();
        let version_hash = version_hash.into();
        let model = model.into();
        if !valid_identity(&binding_id) {
            return Err(OpenAiCompatibleProviderError::InvalidBindingId);
        }
        if !valid_identity(&version_hash) {
            return Err(OpenAiCompatibleProviderError::InvalidVersionHash);
        }
        if !valid_model(&model) {
            return Err(OpenAiCompatibleProviderError::InvalidModel);
        }
        let api_key = api_key
            .map(Zeroizing::new)
            .map(validate_api_key)
            .transpose()?;
        Ok(Self {
            binding_id,
            version_hash,
            base_url: validate_base_url(base_url.as_ref())?,
            model,
            api_key,
            limits: limits.validate()?,
            request_parameters: OpenAiRequestParametersV1::default(),
        })
    }

    /// Freezes the closed, non-secret model Settings consumed by this
    /// OpenAI-compatible adapter.
    pub fn with_request_parameters(
        mut self,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<Self, OpenAiCompatibleProviderError> {
        let mut parsed = OpenAiRequestParametersV1::from_settings(parameters)
            .map_err(|()| OpenAiCompatibleProviderError::InvalidRequestParameters)?;
        parsed.xiaomi_mimo = self.request_parameters.xiaomi_mimo;
        self.request_parameters = parsed;
        Ok(self)
    }

    /// Uses Xiaomi's hosted Chat Completions request parameters.
    pub fn with_xiaomi_mimo(mut self, enabled: bool) -> Self {
        self.request_parameters.xiaomi_mimo = enabled;
        self
    }

    #[must_use]
    pub fn binding_id(&self) -> &str {
        &self.binding_id
    }

    #[must_use]
    pub fn version_hash(&self) -> &str {
        &self.version_hash
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn has_api_key(&self) -> bool {
        self.api_key.is_some()
    }

    #[must_use]
    pub fn limits(&self) -> OpenAiCompatibleLimitsV1 {
        self.limits
    }
}

impl fmt::Debug for OpenAiCompatibleProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatibleProviderConfig")
            .field("binding_id", &self.binding_id)
            .field("version_hash", &self.version_hash)
            .field("base_url", &self.base_url.as_str())
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("limits", &self.limits)
            .finish()
    }
}

/// Result returned by the bounded `GET <base>/models` connection check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAiConnectionTestV1 {
    pub models: Vec<String>,
    /// Optional metadata advertised by OpenAI-compatible catalog extensions.
    /// The standard OpenAI model object contains identity/ownership only, so
    /// every field except `id` can legitimately remain empty.
    pub model_details: Vec<OpenAiDiscoveredModelV1>,
    pub configured_model_available: bool,
}

/// Bounded model metadata read from optional `GET /models` extensions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAiDiscoveredModelV1 {
    pub id: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub capabilities: Vec<String>,
}

/// Production adapter for streaming OpenAI-compatible chat completions.
/// What one provider call sent, recorded beside the counters it returned.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SentRequestV1 {
    bytes: usize,
    /// Leading bytes shared with the previous request on the same provider.
    common_prefix_bytes: usize,
}

pub struct OpenAiCompatibleProvider {
    config: OpenAiCompatibleProviderConfig,
    client: Client,
    models_url: Url,
    completions_url: Url,
    /// Previous request body, so the next call can report the prefix a cache
    /// could still reuse. Concurrent calls on one binding serialize here and the
    /// measurement then reflects whichever call finished last.
    previous_body: Mutex<Option<Vec<u8>>>,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        config: OpenAiCompatibleProviderConfig,
    ) -> Result<Self, OpenAiCompatibleProviderError> {
        let client = Client::builder()
            .connect_timeout(config.limits.connect_timeout)
            .timeout(config.limits.request_timeout)
            .redirect(Policy::none())
            .build()
            .map_err(|_| OpenAiCompatibleProviderError::ClientConstruction)?;
        let models_url = config
            .base_url
            .join("models")
            .map_err(|_| OpenAiCompatibleProviderError::InvalidBaseUrl)?;
        let completions_url = config
            .base_url
            .join("chat/completions")
            .map_err(|_| OpenAiCompatibleProviderError::InvalidBaseUrl)?;
        Ok(Self {
            config,
            client,
            models_url,
            completions_url,
            previous_body: Mutex::new(None),
        })
    }

    /// Records the body just sent and reports the prefix it shares with the
    /// previous one. That is the upper bound of what a prefix cache could reuse.
    fn record_sent_body(&self, body: &[u8]) -> SentRequestV1 {
        let mut previous = self
            .previous_body
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let common_prefix_bytes = previous
            .as_deref()
            .map_or(0, |earlier| common_prefix_bytes(earlier, body));
        *previous = Some(body.to_vec());
        SentRequestV1 {
            bytes: body.len(),
            common_prefix_bytes,
        }
    }

    #[must_use]
    pub fn config(&self) -> &OpenAiCompatibleProviderConfig {
        &self.config
    }

    /// Tests connectivity and returns the provider's bounded model catalog.
    pub fn test_connection(&self) -> Result<OpenAiConnectionTestV1, OpenAiCompatibleProviderError> {
        let cancellation = CancellationToken::default();
        let response = self.send(
            self.client.get(self.models_url.clone()),
            "application/json",
            &cancellation,
        )?;
        let catalog: ModelsResponse =
            response.decode_json(self.config.limits.maximum_response_bytes)?;
        let mut model_details = catalog
            .data
            .into_iter()
            .filter_map(discovered_model)
            .collect::<Vec<_>>();
        model_details.sort_by(|left, right| left.id.cmp(&right.id));
        model_details.dedup_by(|left, right| left.id == right.id);
        let models = model_details
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>();
        let configured_model_available = models.iter().any(|model| model == &self.config.model);
        Ok(OpenAiConnectionTestV1 {
            models,
            model_details,
            configured_model_available,
        })
    }

    /// Sends one streaming text request and reports the exact body size sent.
    ///
    /// The body is written once, prompt first, and those exact bytes are sent:
    /// the measurement and the wire cannot drift, and a parameter that sorts
    /// before `messages` cannot hide the reusable prompt prefix.
    fn streaming_completion_response<'a>(
        &self,
        request: &ModelRequestV1,
        cancellation: &'a CancellationToken,
    ) -> Result<(ProviderResponse<'a>, SentRequestV1), OpenAiCompatibleProviderError> {
        let messages = normalize_messages(&request.input)?;
        let mut body = serde_json::to_value(ChatCompletionRequest {
            model: &self.config.model,
            messages: &messages,
            stream: true,
            stream_options: ChatStreamOptions {
                include_usage: true,
            },
        })
        .map_err(|_| OpenAiCompatibleProviderError::InvalidRequest)?;
        self.config
            .request_parameters
            .with_overrides(&request.parameters)
            .map_err(|()| OpenAiCompatibleProviderError::InvalidRequestParameters)?
            .apply(&mut body);
        let body =
            prompt_first_body(&body).map_err(|_| OpenAiCompatibleProviderError::InvalidRequest)?;
        let sent = self.record_sent_body(&body);
        let response = self.send_completion(body, cancellation)?;
        Ok((response, sent))
    }

    /// Sends one streaming tool request and reports the exact body size sent.
    fn streaming_tool_response<'a>(
        &self,
        request: &ModelToolRequestV1,
        cancellation: &'a CancellationToken,
    ) -> Result<(ProviderResponse<'a>, SentRequestV1), ProviderError> {
        validate_tool_request(request)?;
        let parameters = self
            .config
            .request_parameters
            .with_overrides(&request.parameters)
            .map_err(|()| ProviderError::Failed("OpenAI request parameters are invalid".into()))?;
        let body = openai_tool_request_body(&self.config.model, request, &parameters)?;
        let sent = self.record_sent_body(&body);
        let response = self.send_completion(body, cancellation)?;
        Ok((response, sent))
    }

    fn send_completion<'a>(
        &self,
        body: Vec<u8>,
        cancellation: &'a CancellationToken,
    ) -> Result<ProviderResponse<'a>, OpenAiCompatibleProviderError> {
        let response = self.send(
            self.client
                .post(self.completions_url.clone())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body),
            "text/event-stream",
            cancellation,
        )?;
        Ok(response.success(self.config.limits.maximum_response_bytes)?)
    }

    fn send<'a>(
        &self,
        request: RequestBuilder,
        accept: &'static str,
        cancellation: &'a CancellationToken,
    ) -> Result<ProviderResponse<'a>, OpenAiCompatibleProviderError> {
        let request = request.header(ACCEPT, accept);
        let request = if let Some(api_key) = &self.config.api_key {
            let mut authorization = HeaderValue::from_str(
                Zeroizing::new(format!("Bearer {}", api_key.as_str())).as_str(),
            )
            .map_err(|_| OpenAiCompatibleProviderError::InvalidApiKey)?;
            authorization.set_sensitive(true);
            request.header(reqwest::header::AUTHORIZATION, authorization)
        } else {
            request
        };
        Ok(ProviderResponse::send(request, cancellation)?)
    }
}

/// Length of the longest leading run of equal bytes in two bodies.
fn common_prefix_bytes(earlier: &[u8], current: &[u8]) -> usize {
    earlier
        .iter()
        .zip(current.iter())
        .take_while(|(left, right)| left == right)
        .count()
}

impl fmt::Debug for OpenAiCompatibleProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatibleProvider")
            .field("config", &self.config)
            .field("models_url", &self.models_url)
            .field("completions_url", &self.completions_url)
            .finish_non_exhaustive()
    }
}

impl ProviderEnginePortV1 for OpenAiCompatibleProvider {
    fn binding_id(&self) -> &str {
        self.config.binding_id()
    }

    fn version_hash(&self) -> &str {
        self.config.version_hash()
    }

    fn execute(
        &self,
        request: &ModelRequestV1,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        self.execute_cancellable(request, &CancellationToken::default(), emit)
    }

    fn execute_cancellable(
        &self,
        request: &ModelRequestV1,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let (response, sent) = self
            .streaming_completion_response(request, cancellation)
            .map_err(ProviderError::from)?;
        let limit = self.config.limits.maximum_response_bytes;
        let mut bridge = |event| match event {
            ModelToolEventV1::AssistantOutput { text } => emit(ModelEventV1::AssistantOutput(text)),
            ModelToolEventV1::ReasoningRaw { text } => emit(ModelEventV1::ReasoningRaw(text)),
            ModelToolEventV1::ReasoningSummary { text } => {
                emit(ModelEventV1::ReasoningSummary(text))
            }
            ModelToolEventV1::Progress { text } => emit(ModelEventV1::Progress(text)),
            ModelToolEventV1::Usage {
                input_tokens,
                output_tokens,
                mut cache,
            } => {
                cache.sent_bytes = Some(sent.bytes as u64);
                cache.common_prefix_bytes = Some(sent.common_prefix_bytes as u64);
                emit(ModelEventV1::Usage {
                    input_tokens,
                    output_tokens,
                    cache,
                })
            }
            ModelToolEventV1::ToolCall { .. } => Err(ProviderError::Failed(
                "OpenAI text completion unexpectedly requested a tool".to_owned(),
            )),
        };
        consume_openai_stream(
            BufReader::new(response.take((limit as u64).saturating_add(1))),
            limit,
            &[],
            &self.config.binding_id,
            cancellation,
            &mut bridge,
        )?;
        Ok(ProviderAcceptanceV1::Accepted)
    }

    fn execute_tool_turn_cancellable(
        &self,
        request: &ModelToolRequestV1,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let (response, sent) = self.streaming_tool_response(request, cancellation)?;
        let limit = self.config.limits.maximum_response_bytes;
        let mut bridge = |mut event: ModelToolEventV1| {
            if let ModelToolEventV1::Usage { cache, .. } = &mut event {
                cache.sent_bytes = Some(sent.bytes as u64);
                cache.common_prefix_bytes = Some(sent.common_prefix_bytes as u64);
            }
            emit(event)
        };
        consume_openai_stream(
            BufReader::new(response.take((limit as u64).saturating_add(1))),
            limit,
            &request.tools,
            &self.config.binding_id,
            cancellation,
            &mut bridge,
        )?;
        Ok(ProviderAcceptanceV1::Accepted)
    }
}

impl From<OpenAiCompatibleProviderError> for ProviderError {
    fn from(error: OpenAiCompatibleProviderError) -> Self {
        match error {
            OpenAiCompatibleProviderError::Cancelled => Self::Cancelled,
            OpenAiCompatibleProviderError::ContextWindowExceeded => Self::ContextWindowExceeded,
            OpenAiCompatibleProviderError::RequestTimedOut => Self::RequestTimedOut,
            OpenAiCompatibleProviderError::Transport => Self::TransportFailed,
            OpenAiCompatibleProviderError::HttpStatus {
                status,
                detail,
                retry_after_seconds,
            } => Self::HttpStatus {
                status,
                detail,
                retry_after_seconds,
            },
            other => Self::Failed(other.to_string()),
        }
    }
}

impl From<BoundedJsonError> for OpenAiCompatibleProviderError {
    fn from(error: BoundedJsonError) -> Self {
        match error {
            BoundedJsonError::Cancelled => Self::Cancelled,
            BoundedJsonError::ContextWindowExceeded => Self::ContextWindowExceeded,
            BoundedJsonError::InvalidBaseUrl => Self::InvalidBaseUrl,
            BoundedJsonError::InvalidLimits => Self::InvalidLimits,
            BoundedJsonError::ClientConstruction => Self::ClientConstruction,
            BoundedJsonError::RequestTimedOut => Self::RequestTimedOut,
            BoundedJsonError::Transport => Self::Transport,
            BoundedJsonError::HttpStatus {
                status,
                detail,
                retry_after_seconds,
            } => Self::HttpStatus {
                status,
                detail,
                retry_after_seconds,
            },
            BoundedJsonError::ResponseTooLarge => Self::ResponseTooLarge,
            BoundedJsonError::InvalidJson => Self::InvalidJson,
        }
    }
}

/// Configuration and bounded transport failures. Messages never include an API
/// key, authorization header, response body, or complete request body.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum OpenAiCompatibleProviderError {
    #[error("provider request cancelled")]
    Cancelled,
    #[error("provider context window exceeded")]
    ContextWindowExceeded,
    #[error("provider binding id is invalid")]
    InvalidBindingId,
    #[error("provider version hash is invalid")]
    InvalidVersionHash,
    #[error(
        "provider base URL must be an absolute HTTP(S) URL without credentials, query, or fragment"
    )]
    InvalidBaseUrl,
    #[error("provider model name is invalid")]
    InvalidModel,
    #[error("provider API key is invalid")]
    InvalidApiKey,
    #[error("provider limits are invalid")]
    InvalidLimits,
    #[error("provider request parameters are unsupported or invalid")]
    InvalidRequestParameters,
    #[error("provider HTTP client could not be constructed")]
    ClientConstruction,
    #[error("provider request input is invalid")]
    InvalidRequest,
    #[error("provider request timed out")]
    RequestTimedOut,
    #[error("provider transport failed")]
    Transport,
    /// The provider's own bounded diagnostic, when it sent one: a refusal that
    /// names the offending field is what makes the next attempt different.
    #[error("provider returned HTTP status {status}{detail}")]
    HttpStatus {
        status: u16,
        detail: String,
        retry_after_seconds: Option<u64>,
    },
    #[error("provider response exceeds the configured size bound")]
    ResponseTooLarge,
    #[error("provider response is not valid JSON")]
    InvalidJson,
    #[error("provider completion response is incomplete or unsupported")]
    InvalidCompletionResponse,
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(flatten)]
    metadata: BTreeMap<String, Value>,
}

fn discovered_model(entry: ModelEntry) -> Option<OpenAiDiscoveredModelV1> {
    if !valid_model(&entry.id) {
        return None;
    }
    let context_window = first_u64(
        &entry.metadata,
        &[
            "context_window",
            "max_model_len",
            "max_context_length",
            "context_length",
            "contextWindow",
        ],
    );
    let max_output_tokens = first_u64(
        &entry.metadata,
        &["max_output_tokens", "maximum_output_tokens"],
    );
    let mut capabilities = metadata_capabilities(&entry.metadata);
    capabilities.sort();
    capabilities.dedup();
    Some(OpenAiDiscoveredModelV1 {
        id: entry.id,
        context_window,
        max_output_tokens,
        capabilities,
    })
}

fn first_u64(metadata: &BTreeMap<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| metadata.get(*key).and_then(Value::as_u64))
}

fn metadata_capabilities(metadata: &BTreeMap<String, Value>) -> Vec<String> {
    let mut capabilities = Vec::new();
    let input_modalities = metadata.get("input_modalities").or_else(|| {
        metadata
            .get("architecture")
            .and_then(|value| value.get("input_modalities"))
    });
    if metadata.get("supports_vision").and_then(Value::as_bool) == Some(true)
        || input_modalities
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(|value| value.as_str() == Some("image")))
    {
        capabilities.push("vision".into());
    }
    if let Some(value) = metadata.get("capabilities") {
        match value {
            Value::Array(values) => capabilities.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| valid_capability(value))
                    .map(str::to_owned),
            ),
            Value::Object(values) => capabilities.extend(
                values
                    .iter()
                    .filter(|(_, enabled)| enabled.as_bool() == Some(true))
                    .map(|(name, _)| name)
                    .filter(|value| valid_capability(value))
                    .cloned(),
            ),
            _ => {}
        }
    }
    let supported_parameters = metadata
        .get("supported_parameters")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if supported_parameters
        .iter()
        .any(|parameter| matches!(*parameter, "reasoning" | "reasoning_effort"))
    {
        capabilities.push("reasoning".into());
    }
    if supported_parameters.iter().any(|parameter| {
        matches!(
            *parameter,
            "enable_thinking" | "chat_template_kwargs.enable_thinking"
        )
    }) {
        capabilities.push("thinking_toggle".into());
    }
    for key in [
        "reasoning_efforts",
        "supported_reasoning_efforts",
        "reasoning_effort",
    ] {
        let Some(value) = metadata.get(key) else {
            continue;
        };
        let efforts = match value {
            Value::Array(values) => values.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
            Value::String(value) => vec![value.as_str()],
            _ => Vec::new(),
        };
        for effort in efforts {
            if valid_reasoning_effort(effort) {
                capabilities.push("reasoning".into());
                capabilities.push(format!("reasoning_effort:{effort}"));
            }
        }
    }
    if metadata.get("supports_thinking").and_then(Value::as_bool) == Some(true)
        || metadata
            .get("chat_template_kwargs")
            .and_then(Value::as_object)
            .is_some_and(|kwargs| kwargs.contains_key("enable_thinking"))
    {
        capabilities.push("thinking_toggle".into());
    }
    capabilities
}

fn valid_capability(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/')
        })
}

fn valid_reasoning_effort(value: &str) -> bool {
    matches!(
        value,
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a Value,
    stream: bool,
    stream_options: ChatStreamOptions,
}

#[derive(Serialize)]
struct ChatStreamOptions {
    include_usage: bool,
}

fn validate_base_url(value: &str) -> Result<Url, OpenAiCompatibleProviderError> {
    let mut url = Url::parse(value).map_err(|_| OpenAiCompatibleProviderError::InvalidBaseUrl)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.cannot_be_a_base()
    {
        return Err(OpenAiCompatibleProviderError::InvalidBaseUrl);
    }
    let normalized_path = format!("{}/", url.path().trim_end_matches('/'));
    url.set_path(&normalized_path);
    Ok(url)
}

fn validate_api_key(
    value: Zeroizing<String>,
) -> Result<Zeroizing<String>, OpenAiCompatibleProviderError> {
    if value.is_empty()
        || value.len() > MAX_API_KEY_BYTES
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(OpenAiCompatibleProviderError::InvalidApiKey);
    }
    Ok(value)
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTITY_BYTES && !value.chars().any(char::is_control)
}

fn valid_model(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_MODEL_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':' | b'@')
        })
}

fn normalize_messages(input: &Value) -> Result<Value, OpenAiCompatibleProviderError> {
    use crate::model_tools::{ModelInputRoleV1, normalize_model_input};
    let messages =
        normalize_model_input(input).map_err(|_| OpenAiCompatibleProviderError::InvalidRequest)?;
    messages.into_iter().map(|message| {
        let content = crate::model_images::image_content(&message.content, &message.images, "openai")
            .map_err(|_| OpenAiCompatibleProviderError::InvalidRequest)?;
        Ok(serde_json::json!({"role": match message.role {
            ModelInputRoleV1::System => "system", ModelInputRoleV1::User => "user", ModelInputRoleV1::Assistant => "assistant",
        }, "content":content}))
    }).collect::<Result<Vec<_>, _>>().map(Value::Array)
}

#[cfg(test)]
mod tests {
    #[test]
    fn vision_discovery_uses_advertised_input_modalities() {
        for metadata in [
            serde_json::json!({"supports_vision":true}),
            serde_json::json!({"input_modalities":["text","image"]}),
            serde_json::json!({"architecture":{"input_modalities":["image"]}}),
        ] {
            let metadata = serde_json::from_value(metadata).unwrap();
            assert!(super::metadata_capabilities(&metadata).contains(&"vision".to_owned()));
        }
        assert!(super::metadata_capabilities(&Default::default()).is_empty());
    }
    use std::collections::BTreeMap;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::thread::{self, JoinHandle};

    use serde_json::json;

    use super::*;

    struct FixtureRequest {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    struct FixtureResponse {
        status: u16,
        body: Vec<u8>,
        delay: Duration,
    }

    fn start_fixture(
        handler: impl FnOnce(FixtureRequest) -> FixtureResponse + Send + 'static,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("fixture connection");
            let request = read_request(&mut stream);
            let response = handler(request);
            if !response.delay.is_zero() {
                thread::sleep(response.delay);
            }
            let reason = if response.status == 200 {
                "OK"
            } else {
                "Error"
            };
            let header = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.status,
                reason,
                response.body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&response.body);
        });
        (format!("http://{address}/v1"), handle)
    }

    fn read_request(stream: &mut TcpStream) -> FixtureRequest {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("fixture read timeout");
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        let header_end = loop {
            let read = stream.read(&mut buffer).expect("fixture request");
            assert_ne!(read, 0, "request ended before headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(offset) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break offset + 4;
            }
        };
        let header_text = String::from_utf8(bytes[..header_end].to_vec()).expect("request headers");
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().expect("request line");
        let mut request_parts = request_line.split_whitespace();
        let method = request_parts.next().expect("method").to_owned();
        let path = request_parts.next().expect("path").to_owned();
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
            .collect::<BTreeMap<_, _>>();
        let content_length = headers
            .get("content-length")
            .map_or(0, |value| value.parse::<usize>().expect("content length"));
        while bytes.len() - header_end < content_length {
            let read = stream.read(&mut buffer).expect("fixture body");
            assert_ne!(read, 0, "request ended before body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        FixtureRequest {
            method,
            path,
            headers,
            body: bytes[header_end..header_end + content_length].to_vec(),
        }
    }

    fn config(
        base_url: &str,
        api_key: Option<String>,
        limits: OpenAiCompatibleLimitsV1,
    ) -> OpenAiCompatibleProviderConfig {
        OpenAiCompatibleProviderConfig::new(
            "provider.local",
            "config-v1",
            base_url,
            "local/model:latest",
            api_key,
            limits,
        )
        .expect("provider config")
    }

    #[test]
    fn cancellation_closes_a_silent_provider_connection() {
        for headers in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1024\r\n\r\n",
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 1024\r\n\r\n",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let (received, in_flight) = std::sync::mpsc::channel();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                stream.write_all(headers.as_bytes()).unwrap();
                received.send(()).unwrap();
                // The test server never finishes the response. A local Stop
                // must close the connection before the configured HTTP timeout.
                let result = stream.read(&mut [0]);
                assert!(matches!(result, Ok(0))
                    || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset));
            });
            let provider = OpenAiCompatibleProvider::new(config(
                &url,
                None,
                OpenAiCompatibleLimitsV1::default(),
            ))
            .unwrap();
            let request = ModelRequestV1 {
                input: json!({"messages":[{"role":"user","content":"hello"}]}),
                parameters: BTreeMap::new(),
            };
            let token = CancellationToken::default();
            let cancelling = token.clone();
            let stop = thread::spawn(move || {
                in_flight.recv_timeout(Duration::from_secs(2)).unwrap();
                cancelling.cancel();
            });
            let (done, settled) = std::sync::mpsc::channel();
            let call = thread::spawn(move || {
                done.send(provider.execute_cancellable(&request, &token, &mut |_| Ok(())))
                    .unwrap();
            });
            assert!(matches!(
                settled.recv_timeout(Duration::from_secs(2)).unwrap(),
                Err(ProviderError::Cancelled)
            ));
            stop.join().unwrap();
            call.join().unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn configuration_rejects_unsafe_urls_models_limits_and_redacts_keys() {
        for base_url in [
            "file:///tmp/provider",
            "https://user:secret@example.com/v1",
            "https://example.com/v1?token=secret",
            "https://example.com/v1#fragment",
        ] {
            assert_eq!(
                OpenAiCompatibleProviderConfig::new(
                    "provider.local",
                    "v1",
                    base_url,
                    "model",
                    None,
                    OpenAiCompatibleLimitsV1::default(),
                )
                .expect_err("unsafe URL"),
                OpenAiCompatibleProviderError::InvalidBaseUrl
            );
        }
        assert_eq!(
            OpenAiCompatibleProviderConfig::new(
                "provider.local",
                "v1",
                "https://example.com/v1",
                "bad model",
                None,
                OpenAiCompatibleLimitsV1::default(),
            )
            .expect_err("invalid model"),
            OpenAiCompatibleProviderError::InvalidModel
        );
        assert_eq!(
            OpenAiCompatibleProviderConfig::new(
                "provider.local",
                "v1",
                "https://example.com/v1",
                "model",
                None,
                OpenAiCompatibleLimitsV1 {
                    request_timeout: Duration::ZERO,
                    ..OpenAiCompatibleLimitsV1::default()
                },
            )
            .expect_err("unbounded timeout"),
            OpenAiCompatibleProviderError::InvalidLimits
        );
        let secret = "sk-never-print-this";
        let config = config(
            "https://example.com/v1",
            Some(secret.to_owned()),
            OpenAiCompatibleLimitsV1::default(),
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains(secret));
        assert!(debug.contains("[REDACTED]"));
        assert!(config.has_api_key());
        let provider = OpenAiCompatibleProvider::new(config).expect("redacted provider");
        assert!(!format!("{provider:?}").contains(secret));
    }

    #[test]
    fn connection_test_gets_bounded_sorted_model_catalog() {
        let (base_url, server) = start_fixture(|request| {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/v1/models");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer sk-fixture")
            );
            FixtureResponse {
                status: 200,
                body: serde_json::to_vec(&json!({
                    "object": "list",
                    "data": [
                        {"id": "other-model"},
                        {
                            "id": "local/model:latest",
                            "max_model_len": 32768,
                            "max_output_tokens": 4096,
                            "capabilities": {"vision": true, "audio": false},
                            "supported_parameters": ["reasoning_effort", "enable_thinking"],
                            "supported_reasoning_efforts": ["low", "medium", "high"]
                        },
                        {"id": "other-model"}
                    ]
                }))
                .expect("catalog JSON"),
                delay: Duration::ZERO,
            }
        });
        let provider = OpenAiCompatibleProvider::new(config(
            &base_url,
            Some("sk-fixture".into()),
            OpenAiCompatibleLimitsV1::default(),
        ))
        .expect("provider");
        assert_eq!(
            provider.test_connection().expect("connection test"),
            OpenAiConnectionTestV1 {
                models: vec!["local/model:latest".into(), "other-model".into()],
                model_details: vec![
                    OpenAiDiscoveredModelV1 {
                        id: "local/model:latest".into(),
                        context_window: Some(32_768),
                        max_output_tokens: Some(4_096),
                        capabilities: vec![
                            "reasoning".into(),
                            "reasoning_effort:high".into(),
                            "reasoning_effort:low".into(),
                            "reasoning_effort:medium".into(),
                            "thinking_toggle".into(),
                            "vision".into(),
                        ],
                    },
                    OpenAiDiscoveredModelV1 {
                        id: "other-model".into(),
                        context_window: None,
                        max_output_tokens: None,
                        capabilities: Vec::new(),
                    },
                ],
                configured_model_available: true,
            }
        );
        server.join().expect("fixture server");
    }

    #[test]
    fn completion_posts_streaming_chat_and_emits_chunks_and_usage() {
        let (base_url, server) = start_fixture(|request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/v1/chat/completions");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer sk-fixture")
            );
            let body: Value = serde_json::from_slice(&request.body).expect("request JSON");
            assert_eq!(body["model"], "local/model:latest");
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["reasoning_effort"], "high");
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
            assert_eq!(body["chat_template_kwargs"]["preserve_thinking"], false);
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(body["messages"][0]["content"], "hello");
            let body = [
                format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"reasoning":"Checking "},"finish_reason":null}]})),
                format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"reasoning":"the request."},"finish_reason":null}]})),
                format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":"Hello from "},"finish_reason":null}]})),
                format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":"fixture"},"finish_reason":null}]})),
                format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})),
                format!("data: {}\n\n", json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10,"prompt_cache_hit_tokens":5,"prompt_cache_miss_tokens":2}})),
                "data: [DONE]\n\n".to_owned(),
            ].concat();
            FixtureResponse {
                status: 200,
                body: body.into_bytes(),
                delay: Duration::ZERO,
            }
        });
        let provider = OpenAiCompatibleProvider::new(
            config(
                &base_url,
                Some("sk-fixture".into()),
                OpenAiCompatibleLimitsV1::default(),
            )
            .with_request_parameters(&BTreeMap::from([
                ("reasoningEffort".into(), json!("medium")),
                ("enableThinking".into(), json!(true)),
                ("preserveThinking".into(), json!(false)),
            ]))
            .expect("reasoning parameters"),
        )
        .expect("provider");
        let mut events = Vec::new();
        assert_eq!(
            provider
                .execute(
                    &ModelRequestV1 {
                        input: json!("hello"),
                        parameters: BTreeMap::from([
                            ("reasoningEffort".into(), json!("high")),
                            ("enableThinking".into(), json!(false)),
                        ]),
                    },
                    &mut |event| {
                        events.push(event);
                        Ok(())
                    }
                )
                .expect("completion"),
            ProviderAcceptanceV1::Accepted
        );
        // The usage event also carries the exact size of the body that was sent,
        // so the billed prompt count can be compared against it afterwards.
        let (usage, content) = events.split_last().expect("usage event");
        assert!(matches!(
            content,
            [
                ModelEventV1::ReasoningRaw(_),
                ModelEventV1::ReasoningRaw(_),
                ModelEventV1::AssistantOutput(_),
                ModelEventV1::AssistantOutput(_),
            ]
        ));
        let ModelEventV1::Usage {
            input_tokens,
            output_tokens,
            cache,
        } = usage
        else {
            panic!("last event is not usage: {usage:?}");
        };
        assert_eq!((*input_tokens, *output_tokens), (7, 3));
        assert_eq!(cache.cached_input_tokens, Some(5));
        assert_eq!(cache.cache_miss_input_tokens, Some(2));
        assert_eq!(cache.total_tokens, Some(10));
        assert!(cache.sent_bytes.is_some_and(|bytes| bytes > 0));
        // Nothing was sent before on this provider, so no prefix could be reused.
        assert_eq!(cache.common_prefix_bytes, Some(0));
        server.join().expect("fixture server");
    }

    #[test]
    fn response_size_and_request_timeout_are_enforced() {
        let limits = OpenAiCompatibleLimitsV1 {
            maximum_response_bytes: 64,
            ..OpenAiCompatibleLimitsV1::default()
        };
        let (base_url, server) = start_fixture(|request| {
            assert!(!request.headers.contains_key("authorization"));
            FixtureResponse {
                status: 200,
                body: vec![b'x'; 65],
                delay: Duration::ZERO,
            }
        });
        let provider = OpenAiCompatibleProvider::new(config(&base_url, None, limits))
            .expect("bounded provider");
        assert_eq!(
            provider.test_connection(),
            Err(OpenAiCompatibleProviderError::ResponseTooLarge)
        );
        server.join().expect("fixture server");

        let timeout_limits = OpenAiCompatibleLimitsV1 {
            request_timeout: Duration::from_millis(100),
            ..OpenAiCompatibleLimitsV1::default()
        };
        let (base_url, server) = start_fixture(|_| FixtureResponse {
            status: 200,
            body: br#"{"data":[]}"#.to_vec(),
            delay: Duration::from_millis(500),
        });
        let provider = OpenAiCompatibleProvider::new(config(&base_url, None, timeout_limits))
            .expect("timeout provider");
        assert_eq!(
            provider.test_connection(),
            Err(OpenAiCompatibleProviderError::RequestTimedOut)
        );
        server.join().expect("fixture server");
    }

    #[test]
    fn invalid_completion_does_not_emit_partial_events() {
        let (base_url, server) = start_fixture(|_| FixtureResponse {
            status: 200,
            body: br#"{"choices":[{"message":{"content":"answer"}}]}"#.to_vec(),
            delay: Duration::ZERO,
        });
        let provider = OpenAiCompatibleProvider::new(config(
            &base_url,
            None,
            OpenAiCompatibleLimitsV1::default(),
        ))
        .expect("provider");
        let mut events = Vec::new();
        assert_eq!(
            provider.execute(
                &ModelRequestV1 {
                    input: json!("hello"),
                    parameters: Default::default(),
                },
                &mut |event| {
                    events.push(event);
                    Ok(())
                }
            ),
            Err(ProviderError::Failed(
                "OpenAI stream contained an unsupported SSE field".to_owned()
            ))
        );
        assert!(events.is_empty());
        server.join().expect("fixture server");
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::common_prefix_bytes;

    #[test]
    fn the_shared_prefix_is_the_longest_equal_leading_run() {
        assert_eq!(common_prefix_bytes(b"", b"abc"), 0);
        assert_eq!(common_prefix_bytes(b"abc", b""), 0);
        assert_eq!(common_prefix_bytes(b"abc", b"abc"), 3);
        assert_eq!(common_prefix_bytes(b"abcdef", b"abcxyz"), 3);
        assert_eq!(common_prefix_bytes(b"abc", b"abcdef"), 3);
        // A change at the very start leaves nothing to reuse.
        assert_eq!(common_prefix_bytes(b"xyz", b"abc"), 0);
    }
}

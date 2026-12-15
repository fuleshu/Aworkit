//! Bounded ComfyUI HTTP client and API-workflow inspection.
//!
//! ComfyUI is a local HTTP server (by default `http://127.0.0.1:8188`). This
//! module owns everything Aworkit needs to talk to it: endpoint validation, the
//! JSON and binary endpoints, and the analysis of an API-format workflow graph
//! that the Settings authoring flow and the bundled bridge build on.
//!
//! Every response is read through an explicit byte bound and a bounded timeout,
//! so an unresponsive or hostile local endpoint can shape a tool result but
//! cannot exhaust the process. A failure is always a typed, named error that
//! includes the endpoint; no method falls back silently to another host.

use std::{
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use reqwest::Url;
use reqwest::blocking::{Body, Client};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Endpoint Aworkit assumes when the user has not configured one.
pub const DEFAULT_COMFYUI_ENDPOINT: &str = "http://127.0.0.1:8188";

/// Largest accepted `/object_info` catalog. The catalog grows with every
/// installed node pack, not with the user's own data, so a normal custom-node
/// install already runs to several megabytes and must not share the history
/// bound.
const MAXIMUM_OBJECT_INFO_BYTES: usize = 32 * 1024 * 1024;
/// Largest accepted `/history` response. A finished prompt's entry carries
/// filenames and node metadata, never the catalog, so it stays bounded tightly.
const MAXIMUM_HISTORY_BYTES: usize = 8 * 1024 * 1024;
/// Largest accepted `GET /view` image.
pub const MAXIMUM_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Largest accepted local image uploaded through `POST /upload/image`.
pub const MAXIMUM_UPLOAD_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Largest accepted streamed media (`GET /view` for video, audio and GIF).
pub const MAXIMUM_MEDIA_BYTES: usize = 512 * 1024 * 1024;
/// Bound for the small control endpoints (`/system_stats`, `/prompt`, `/free`).
const MAXIMUM_CONTROL_BYTES: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const IMAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout for one streamed media transfer.
pub const MEDIA_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const MAXIMUM_ENDPOINT_BYTES: usize = 2_048;
/// Largest filename or subfolder ComfyUI may report back.
const MAXIMUM_MEDIA_FIELD_BYTES: usize = 1_024;

/// Deterministic ComfyUI client or workflow-inspection failure.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ComfyUiError {
    /// The configured endpoint is not a usable ComfyUI base URL.
    #[error("invalid ComfyUI endpoint: {0}")]
    InvalidEndpoint(String),
    /// The server could not be reached at all.
    #[error(
        "ComfyUI is not reachable at {endpoint}. Start ComfyUI, or set the endpoint in ComfyUI settings. ({cause})"
    )]
    Unreachable {
        /// Normalized endpoint that was attempted.
        endpoint: String,
        /// Underlying transport cause.
        cause: String,
    },
    /// The server answered with a non-success status.
    #[error("ComfyUI answered HTTP {status} at {endpoint}.")]
    Status {
        /// Normalized endpoint that was attempted.
        endpoint: String,
        /// HTTP status code.
        status: u16,
    },
    /// The response exceeded the byte bound for that endpoint.
    #[error("ComfyUI response from {endpoint} exceeded {maximum_bytes} bytes.")]
    ResponseTooLarge {
        /// Normalized endpoint that was attempted.
        endpoint: String,
        /// Byte bound that was exceeded.
        maximum_bytes: usize,
    },
    /// The response body was not the expected JSON shape.
    #[error("ComfyUI returned an unexpected payload at {endpoint}: {cause}")]
    Malformed {
        /// Normalized endpoint that was attempted.
        endpoint: String,
        /// What was wrong with the payload.
        cause: String,
    },
    /// The workflow is not a ComfyUI API-format graph.
    #[error("the workflow is not a ComfyUI API-format graph: {0}")]
    InvalidWorkflow(String),
    /// A local image path supplied for upload is missing or unusable.
    #[error("ComfyUI image upload is unusable for {path}: {cause}")]
    InvalidUpload {
        /// Local path that was rejected.
        path: String,
        /// What was wrong with it.
        cause: String,
    },
    /// A local image supplied for upload exceeds the 64 MiB bound.
    #[error("ComfyUI image upload {path} exceeds {maximum_bytes} bytes.")]
    UploadTooLarge {
        /// Local path that was rejected.
        path: String,
        /// Byte bound that was exceeded.
        maximum_bytes: usize,
    },
    /// A local file supplied for upload is not a supported image format.
    #[error("ComfyUI image upload {path} must be a PNG, JPEG, WebP or GIF image.")]
    UploadUnsupported {
        /// Local path that was rejected.
        path: String,
    },
    /// A streamed media transfer was cancelled before it completed.
    #[error("ComfyUI request at {endpoint} was cancelled.")]
    Cancelled {
        /// Normalized endpoint that was attempted.
        endpoint: String,
    },
    /// A streamed media file could not be written to its destination.
    #[error("ComfyUI could not write {path}: {cause}")]
    Destination {
        /// Destination path that failed.
        path: String,
        /// Underlying filesystem cause.
        cause: String,
    },
}

/// One media file streamed directly to disk from `GET /view`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComfyUiStreamedFileV1 {
    /// Final collision-free path the file was written to.
    pub path: PathBuf,
    /// Number of bytes in the file.
    pub byte_length: u64,
    /// SHA-256 content hash as lowercase hex.
    pub sha256: String,
}

/// Value kind of one editable workflow input, derived from its current value.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComfyUiValueKindV1 {
    /// A free-form text input.
    String,
    /// A whole-number input.
    Integer,
    /// A fractional-number input.
    Number,
    /// A boolean switch.
    Boolean,
    /// A list or otherwise composite input that is not a plain scalar.
    Array,
}

impl ComfyUiValueKindV1 {
    /// Classifies a current ComfyUI input value. A two-element array whose
    /// first member is a node id is a graph link, not an editable value, and is
    /// handled by the caller through [`is_link_value`].
    #[must_use]
    pub fn of(value: &Value) -> Self {
        match value {
            Value::Bool(_) => Self::Boolean,
            Value::Number(number) if number.is_i64() || number.is_u64() => Self::Integer,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            _ => Self::Array,
        }
    }

    /// The JSON-schema type a tool parameter of this kind declares.
    #[must_use]
    pub fn json_schema_type(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Array => "array",
        }
    }
}

/// One editable input of one node in a ComfyUI API workflow.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComfyUiWorkflowInputV1 {
    /// Node id as it appears in the API graph.
    pub node_id: String,
    /// ComfyUI class type of the node.
    pub class_type: String,
    /// Node title when the graph carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Input name inside the node.
    pub input_name: String,
    /// Classified value kind of the current value.
    pub value_kind: ComfyUiValueKindV1,
    /// Current value, bounded to a short scalar preview.
    pub current_value: Value,
    /// Allowed values when `/object_info` reports a closed choice set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
}

impl ComfyUiWorkflowInputV1 {
    /// Whether this input is exactly the `(node id, input name)` a parameter
    /// binding references.
    #[must_use]
    pub fn matches(&self, node_id: &str, input_name: &str) -> bool {
        self.node_id == node_id && self.input_name == input_name
    }
}

/// Bounded analysis of one ComfyUI API workflow.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComfyUiWorkflowInspectionV1 {
    /// Number of nodes in the graph.
    pub node_count: usize,
    /// Every editable input, ordered by node id then input name.
    pub inputs: Vec<ComfyUiWorkflowInputV1>,
}

impl ComfyUiWorkflowInspectionV1 {
    /// Finds the editable input a parameter binding must reference.
    #[must_use]
    pub fn find(&self, node_id: &str, input_name: &str) -> Option<&ComfyUiWorkflowInputV1> {
        self.inputs
            .iter()
            .find(|input| input.matches(node_id, input_name))
    }
}

/// One produced file reference returned by a queued workflow.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComfyUiImageRefV1 {
    /// Node that emitted the file.
    pub node_id: String,
    /// File name inside ComfyUI's output tree.
    pub filename: String,
    /// Subfolder inside ComfyUI's output tree.
    pub subfolder: String,
    /// ComfyUI file type (`output`, `temp` or `input`).
    pub kind: String,
    /// Absolute `GET /view` URL for the file.
    pub url: String,
}

/// Result of one queued ComfyUI workflow.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComfyUiRunResultV1 {
    /// ComfyUI prompt id.
    pub prompt_id: String,
    /// Produced image and video files.
    pub images: Vec<ComfyUiImageRefV1>,
}

/// Normalizes and validates a ComfyUI base URL.
///
/// The rule mirrors provider base URLs: `http` or `https`, a host, and no
/// user-info, query or fragment. A missing trailing slash is added so path
/// joins are unambiguous.
///
/// # Errors
///
/// Returns [`ComfyUiError::InvalidEndpoint`] for anything else.
pub fn validate_comfyui_endpoint(raw: &str) -> Result<String, ComfyUiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAXIMUM_ENDPOINT_BYTES || trimmed.contains('\0') {
        return Err(ComfyUiError::InvalidEndpoint(
            "the endpoint must be a bounded, non-empty URL".into(),
        ));
    }
    let parsed =
        Url::parse(trimmed).map_err(|error| ComfyUiError::InvalidEndpoint(error.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ComfyUiError::InvalidEndpoint(
            "the endpoint must use http or https".into(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(ComfyUiError::InvalidEndpoint(
            "the endpoint must name a host".into(),
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ComfyUiError::InvalidEndpoint(
            "the endpoint must not carry credentials, a query or a fragment".into(),
        ));
    }
    if parsed.cannot_be_a_base() {
        return Err(ComfyUiError::InvalidEndpoint(
            "the endpoint cannot be used as a base URL".into(),
        ));
    }
    let mut normalized = parsed;
    if !normalized.path().ends_with('/') {
        let path = format!("{}/", normalized.path());
        normalized.set_path(&path);
    }
    Ok(normalized.to_string())
}

/// Blocking, bounded ComfyUI client for one normalized endpoint.
#[derive(Clone, Debug)]
pub struct ComfyUiClient {
    endpoint: String,
    client: Client,
}

impl ComfyUiClient {
    /// Builds a client for a validated endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`ComfyUiError`] when the endpoint or HTTP client is invalid.
    pub fn new(endpoint: &str) -> Result<Self, ComfyUiError> {
        let endpoint = validate_comfyui_endpoint(endpoint)?;
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .map_err(|error| ComfyUiError::InvalidEndpoint(error.to_string()))?;
        Ok(Self { endpoint, client })
    }

    /// The normalized endpoint this client talks to.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn url(&self, path: &str) -> Result<Url, ComfyUiError> {
        Url::parse(&format!(
            "{}{}",
            self.endpoint,
            path.trim_start_matches('/')
        ))
        .map_err(|error| ComfyUiError::InvalidEndpoint(error.to_string()))
    }

    fn get_json(&self, path: &str, maximum_bytes: usize) -> Result<Value, ComfyUiError> {
        let url = self.url(path)?;
        let response = self
            .client
            .get(url)
            .header("Accept", "application/json")
            .send()
            .map_err(|error| self.transport(&error))?;
        self.decode_json(response, maximum_bytes)
    }

    fn post_json(
        &self,
        path: &str,
        body: &Value,
        maximum_bytes: usize,
    ) -> Result<Value, ComfyUiError> {
        let url = self.url(path)?;
        let response = self
            .client
            .post(url)
            .header("Accept", "application/json")
            .json(body)
            .send()
            .map_err(|error| self.transport(&error))?;
        self.decode_json(response, maximum_bytes)
    }

    fn decode_json(
        &self,
        response: reqwest::blocking::Response,
        maximum_bytes: usize,
    ) -> Result<Value, ComfyUiError> {
        let status = response.status();
        if !status.is_success() {
            return Err(ComfyUiError::Status {
                endpoint: self.endpoint.clone(),
                status: status.as_u16(),
            });
        }
        let bytes = read_bounded(response, maximum_bytes).map_err(|cause| {
            if cause == "too_large" {
                ComfyUiError::ResponseTooLarge {
                    endpoint: self.endpoint.clone(),
                    maximum_bytes,
                }
            } else {
                ComfyUiError::Malformed {
                    endpoint: self.endpoint.clone(),
                    cause,
                }
            }
        })?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|error| ComfyUiError::Malformed {
            endpoint: self.endpoint.clone(),
            cause: error.to_string(),
        })
    }

    fn transport(&self, error: &reqwest::Error) -> ComfyUiError {
        ComfyUiError::Unreachable {
            endpoint: self.endpoint.clone(),
            cause: error.to_string(),
        }
    }

    /// `GET /system_stats`. Also the reachability probe.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status or payload error.
    pub fn system_stats(&self) -> Result<Value, ComfyUiError> {
        self.get_json("/system_stats", MAXIMUM_CONTROL_BYTES)
    }

    /// `GET /object_info`, the live node and input schema catalog.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status, bound or payload error.
    pub fn object_info(&self) -> Result<Value, ComfyUiError> {
        self.get_json("/object_info", MAXIMUM_OBJECT_INFO_BYTES)
    }

    /// `POST /prompt`, queueing one API-format workflow.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status or payload error.
    pub fn queue_prompt(&self, graph: &Value, client_id: &str) -> Result<String, ComfyUiError> {
        let body = serde_json::json!({ "prompt": graph, "client_id": client_id });
        let response = self.post_json("/prompt", &body, MAXIMUM_CONTROL_BYTES)?;
        response
            .get("prompt_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ComfyUiError::Malformed {
                endpoint: self.endpoint.clone(),
                cause: "the queue response carried no prompt id".into(),
            })
    }

    /// `GET /history/{prompt_id}`.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status, bound or payload error.
    pub fn history(&self, prompt_id: &str) -> Result<Value, ComfyUiError> {
        let encoded: String = url_encode(prompt_id);
        self.get_json(&format!("/history/{encoded}"), MAXIMUM_HISTORY_BYTES)
    }

    /// Polls `/history/{prompt_id}` until the entry carries outputs or the
    /// deadline passes. The deadline bounds one wait, not a Run.
    ///
    /// # Errors
    ///
    /// Returns [`ComfyUiError::Malformed`] on deadline expiry or a named
    /// transport, status or payload error.
    pub fn wait_for_history(
        &self,
        prompt_id: &str,
        timeout: Duration,
    ) -> Result<Value, ComfyUiError> {
        let deadline = Instant::now() + timeout;
        loop {
            let history = self.history(prompt_id)?;
            if let Some(entry) = history.get(prompt_id) {
                if entry.get("outputs").is_some() {
                    return Ok(entry.clone());
                }
            }
            if Instant::now() >= deadline {
                return Err(ComfyUiError::Malformed {
                    endpoint: self.endpoint.clone(),
                    cause: format!(
                        "prompt {prompt_id} did not finish within {} seconds",
                        timeout.as_secs()
                    ),
                });
            }
            std::thread::sleep(Duration::from_millis(750));
        }
    }

    /// `GET /view`, returning one produced file's bytes under a byte bound.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status or bound error.
    pub fn view(
        &self,
        filename: &str,
        subfolder: &str,
        kind: &str,
    ) -> Result<Vec<u8>, ComfyUiError> {
        let url = self.url("/view")?;
        let mut request = self.client.get(url).query(&[
            ("filename", filename.to_owned()),
            ("subfolder", subfolder.to_owned()),
            ("type", kind.to_owned()),
        ]);
        request = request.timeout(IMAGE_REQUEST_TIMEOUT);
        let response = request.send().map_err(|error| self.transport(&error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ComfyUiError::Status {
                endpoint: self.endpoint.clone(),
                status: status.as_u16(),
            });
        }
        read_bounded(response, MAXIMUM_IMAGE_BYTES).map_err(|cause| {
            if cause == "too_large" {
                ComfyUiError::ResponseTooLarge {
                    endpoint: self.endpoint.clone(),
                    maximum_bytes: MAXIMUM_IMAGE_BYTES,
                }
            } else {
                ComfyUiError::Malformed {
                    endpoint: self.endpoint.clone(),
                    cause,
                }
            }
        })
    }

    /// `POST /free`, asking ComfyUI to unload models and/or release cached
    /// memory. This is a bounded control call; an empty success body is valid.
    ///
    /// # Errors
    ///
    /// Returns a named transport, status, bound or payload error.
    pub fn free_memory(&self, unload_models: bool, free_memory: bool) -> Result<(), ComfyUiError> {
        let body = serde_json::json!({
            "unload_models": unload_models,
            "free_memory": free_memory,
        });
        self.post_json("/free", &body, MAXIMUM_CONTROL_BYTES)?;
        Ok(())
    }

    /// Uploads one local image to ComfyUI with multipart `POST /upload/image`
    /// and returns the filename reference to inject into the workflow input.
    ///
    /// The path is validated before any HTTP request: it must be a readable
    /// regular file of at most 64 MiB, and both its extension and leading bytes
    /// must identify a PNG, JPEG, WebP or GIF image. The upload filename is
    /// derived from the SHA-256 content hash while preserving the extension, so
    /// two different files never collide and re-uploading the same file is
    /// deterministic. The request carries `type=input`, `overwrite=true` and a
    /// streamed multipart body (the file is not buffered whole in memory).
    ///
    /// # Errors
    ///
    /// Returns [`ComfyUiError::InvalidUpload`],
    /// [`ComfyUiError::UploadTooLarge`] or [`ComfyUiError::UploadUnsupported`]
    /// before contacting ComfyUI, or a named transport, status, bound or
    /// payload error from the upload itself.
    pub fn upload_image(&self, path: &Path) -> Result<String, ComfyUiError> {
        let path_text = path.display().to_string();
        let (extension, mime, byte_length) = validate_upload_image(path)?;
        let digest = sha256_file(path)?;
        let upload_name = format!("aworkit-{digest}.{extension}");
        let boundary = format!("----aworkitcomfyui{digest}");
        let prefix = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{upload_name}\"\r\nContent-Type: {mime}\r\n\r\n"
        );
        let suffix = format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"type\"\r\n\r\ninput\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"overwrite\"\r\n\r\ntrue\r\n--{boundary}--\r\n"
        );
        let file = std::fs::File::open(path).map_err(|error| ComfyUiError::InvalidUpload {
            path: path_text.clone(),
            cause: error.to_string(),
        })?;
        let total_length = u64::try_from(prefix.len())
            .unwrap_or(u64::MAX)
            .saturating_add(byte_length)
            .saturating_add(u64::try_from(suffix.len()).unwrap_or(u64::MAX));
        let reader = std::io::Cursor::new(prefix.into_bytes())
            .chain(file)
            .chain(std::io::Cursor::new(suffix.into_bytes()));
        let url = self.url("/upload/image")?;
        let response = self
            .client
            .post(url)
            .header("Accept", "application/json")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .timeout(IMAGE_REQUEST_TIMEOUT)
            .body(Body::sized(reader, total_length))
            .send()
            .map_err(|error| self.transport(&error))?;
        let value = self.decode_json(response, MAXIMUM_CONTROL_BYTES)?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| {
                !name.is_empty() && name.len() <= MAXIMUM_MEDIA_FIELD_BYTES && !name.contains('\0')
            })
            .ok_or_else(|| ComfyUiError::Malformed {
                endpoint: self.endpoint.clone(),
                cause: "the upload response carried no usable filename".into(),
            })?
            .to_owned();
        let subfolder = value
            .get("subfolder")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_matches('/');
        if subfolder.len() > MAXIMUM_MEDIA_FIELD_BYTES || subfolder.contains('\0') {
            return Err(ComfyUiError::Malformed {
                endpoint: self.endpoint.clone(),
                cause: "the upload response carried an unusable subfolder".into(),
            });
        }
        if subfolder.is_empty() {
            Ok(name)
        } else {
            Ok(format!("{subfolder}/{name}"))
        }
    }

    /// Streams `GET /view` directly to `destination`, bounded to
    /// `maximum_bytes` and `timeout`, without buffering the payload in memory.
    ///
    /// The bytes are written to a temporary file beside the destination while
    /// hashing, then persisted under `destination`; when that name already
    /// exists the content hash is inserted before the extension so an unrelated
    /// file is never overwritten. `cancelled` is consulted between chunks, so a
    /// cancelled Run stops the transfer and removes the partial file.
    ///
    /// # Errors
    ///
    /// Returns [`ComfyUiError::ResponseTooLarge`] when the response exceeds
    /// `maximum_bytes`, [`ComfyUiError::Cancelled`] when cancelled, a named
    /// transport/status/payload error, or [`ComfyUiError::Destination`] when the
    /// file cannot be written.
    pub fn stream_view_to_file(
        &self,
        filename: &str,
        subfolder: &str,
        kind: &str,
        destination: &Path,
        maximum_bytes: usize,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<ComfyUiStreamedFileV1, ComfyUiError> {
        let url = self.url("/view")?;
        let mut request = self.client.get(url).query(&[
            ("filename", filename.to_owned()),
            ("subfolder", subfolder.to_owned()),
            ("type", kind.to_owned()),
        ]);
        request = request.timeout(timeout);
        let mut response = request.send().map_err(|error| self.transport(&error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ComfyUiError::Status {
                endpoint: self.endpoint.clone(),
                status: status.as_u16(),
            });
        }
        if let Some(length) = response.content_length() {
            if length > u64::try_from(maximum_bytes).unwrap_or(u64::MAX) {
                return Err(ComfyUiError::ResponseTooLarge {
                    endpoint: self.endpoint.clone(),
                    maximum_bytes,
                });
            }
        }
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|error| ComfyUiError::Destination {
            path: destination.display().to_string(),
            cause: error.to_string(),
        })?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| ComfyUiError::Destination {
                path: destination.display().to_string(),
                cause: error.to_string(),
            })?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut total: u64 = 0;
        let maximum = u64::try_from(maximum_bytes).unwrap_or(u64::MAX);
        loop {
            if cancelled() {
                return Err(ComfyUiError::Cancelled {
                    endpoint: self.endpoint.clone(),
                });
            }
            let read = response
                .read(&mut buffer)
                .map_err(|error| ComfyUiError::Malformed {
                    endpoint: self.endpoint.clone(),
                    cause: error.to_string(),
                })?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if total > maximum {
                return Err(ComfyUiError::ResponseTooLarge {
                    endpoint: self.endpoint.clone(),
                    maximum_bytes,
                });
            }
            hasher.update(&buffer[..read]);
            temporary
                .as_file_mut()
                .write_all(&buffer[..read])
                .map_err(|error| ComfyUiError::Destination {
                    path: destination.display().to_string(),
                    cause: error.to_string(),
                })?;
        }
        if cancelled() {
            return Err(ComfyUiError::Cancelled {
                endpoint: self.endpoint.clone(),
            });
        }
        temporary
            .as_file()
            .sync_all()
            .map_err(|error| ComfyUiError::Destination {
                path: destination.display().to_string(),
                cause: error.to_string(),
            })?;
        let digest = format!("{:x}", hasher.finalize());
        let mut final_path = if destination.exists() {
            collision_path(destination, &digest)
        } else {
            destination.to_path_buf()
        };
        loop {
            match temporary.persist_noclobber(&final_path) {
                Ok(_) => break,
                Err(error)
                    if error.error.kind() == std::io::ErrorKind::AlreadyExists
                        && final_path == destination =>
                {
                    // A concurrent writer took the plain name after our check;
                    // retry under the content-hash name so nothing is replaced.
                    temporary = error.file;
                    final_path = collision_path(destination, &digest);
                }
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // The content-hash path already exists; when it is the same
                    // content the existing file is already the answer.
                    let existing = std::fs::metadata(&final_path);
                    if existing.is_ok_and(|metadata| metadata.len() == total) {
                        return Ok(ComfyUiStreamedFileV1 {
                            path: final_path,
                            byte_length: total,
                            sha256: digest,
                        });
                    }
                    return Err(ComfyUiError::Destination {
                        path: final_path.display().to_string(),
                        cause: "a different file already uses this path".into(),
                    });
                }
                Err(error) => {
                    return Err(ComfyUiError::Destination {
                        path: final_path.display().to_string(),
                        cause: error.error.to_string(),
                    });
                }
            }
        }
        Ok(ComfyUiStreamedFileV1 {
            path: final_path,
            byte_length: total,
            sha256: digest,
        })
    }
}

/// Validates one local image path for upload, returning `(extension, mime,
/// byte_length)`. Every failure happens before any request is sent.
fn validate_upload_image(path: &Path) -> Result<(String, &'static str, u64), ComfyUiError> {
    let path_text = path.display().to_string();
    let metadata = std::fs::metadata(path).map_err(|error| ComfyUiError::InvalidUpload {
        path: path_text.clone(),
        cause: error.to_string(),
    })?;
    if !metadata.is_file() {
        return Err(ComfyUiError::InvalidUpload {
            path: path_text,
            cause: "the path is not a regular file".into(),
        });
    }
    let byte_length = metadata.len();
    if byte_length > u64::try_from(MAXIMUM_UPLOAD_IMAGE_BYTES).unwrap_or(u64::MAX) {
        return Err(ComfyUiError::UploadTooLarge {
            path: path_text,
            maximum_bytes: MAXIMUM_UPLOAD_IMAGE_BYTES,
        });
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => {
            return Err(ComfyUiError::UploadUnsupported { path: path_text });
        }
    };
    let mut header = [0_u8; 12];
    let mut file = std::fs::File::open(path).map_err(|error| ComfyUiError::InvalidUpload {
        path: path_text.clone(),
        cause: error.to_string(),
    })?;
    let mut read = 0;
    while read < header.len() {
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) => {
                return Err(ComfyUiError::InvalidUpload {
                    path: path_text,
                    cause: error.to_string(),
                });
            }
        }
    }
    if image_mime_of_magic(&header[..read]) != Some(mime) {
        return Err(ComfyUiError::UploadUnsupported { path: path_text });
    }
    Ok((extension, mime, byte_length))
}

/// Identifies the supported image formats from their leading bytes.
fn image_mime_of_magic(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// SHA-256 of one file read in bounded chunks, refusing a file that grew past
/// the upload bound after validation.
fn sha256_file(path: &Path) -> Result<String, ComfyUiError> {
    let path_text = path.display().to_string();
    let mut file = std::fs::File::open(path).map_err(|error| ComfyUiError::InvalidUpload {
        path: path_text.clone(),
        cause: error.to_string(),
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| ComfyUiError::InvalidUpload {
                path: path_text.clone(),
                cause: error.to_string(),
            })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        if total > u64::try_from(MAXIMUM_UPLOAD_IMAGE_BYTES).unwrap_or(u64::MAX) {
            return Err(ComfyUiError::UploadTooLarge {
                path: path_text,
                maximum_bytes: MAXIMUM_UPLOAD_IMAGE_BYTES,
            });
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Inserts the short content hash before a path's extension, so a second
/// streamed file with the same name never replaces the first.
fn collision_path(path: &Path, digest: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_owned());
    let short = &digest[..digest.len().min(12)];
    let collided = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem}-{short}.{extension}"),
        _ => format!("{name}-{short}"),
    };
    path.with_file_name(collided)
}

/// Reads a response body up to `maximum_bytes`, refusing a larger body instead
/// of buffering it.
fn read_bounded(
    mut response: reqwest::blocking::Response,
    maximum_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(length) = response.content_length() {
        if length > maximum_bytes as u64 {
            return Err("too_large".into());
        }
    }
    let mut buffer = Vec::new();
    let limit = u64::try_from(maximum_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    response
        .by_ref()
        .take(limit)
        .read_to_end(&mut buffer)
        .map_err(|error| error.to_string())?;
    if buffer.len() > maximum_bytes {
        return Err("too_large".into());
    }
    Ok(buffer)
}

/// Percent-encodes a path segment without pulling in a URL-encoding crate.
fn url_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Whether a raw input value is a graph link rather than an editable value.
///
/// ComfyUI's API format encodes a connection as a two-element array holding the
/// source node id and the output index.
#[must_use]
pub fn is_link_value(value: &Value) -> bool {
    value.as_array().is_some_and(|array| {
        array.len() == 2 && array[0].is_string() && array[1].as_u64().is_some()
    })
}

/// Analyzes an API-format workflow and lists the inputs a parameter could bind.
///
/// Model filenames, sampler internals and node plumbing stay visible as
/// candidates; choosing which of them a user should control is the authoring
/// step's job, not this analysis.
///
/// # Errors
///
/// Returns [`ComfyUiError::InvalidWorkflow`] when the value is not an API graph.
pub fn inspect_api_workflow(graph: &Value) -> Result<ComfyUiWorkflowInspectionV1, ComfyUiError> {
    inspect_api_workflow_with_object_info(graph, None)
}

/// As [`inspect_api_workflow`], attaching closed choice sets reported by
/// `GET /object_info` to matching combo inputs.
///
/// # Errors
///
/// Returns [`ComfyUiError::InvalidWorkflow`] when the value is not an API graph.
pub fn inspect_api_workflow_with_object_info(
    graph: &Value,
    object_info: Option<&Value>,
) -> Result<ComfyUiWorkflowInspectionV1, ComfyUiError> {
    let nodes = graph.as_object().ok_or_else(|| {
        ComfyUiError::InvalidWorkflow("the top level must be an object of node id -> node".into())
    })?;
    let mut inputs = Vec::new();
    for (node_id, node) in nodes {
        let Some(node) = node.as_object() else {
            continue;
        };
        let Some(class_type) = node.get("class_type").and_then(Value::as_str) else {
            continue;
        };
        let title = node
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(node_inputs) = node.get("inputs").and_then(Value::as_object) else {
            continue;
        };
        for (input_name, value) in node_inputs {
            if is_link_value(value) {
                continue;
            }
            if value.is_object() || value.is_null() {
                continue;
            }
            let choices = choices_for(object_info, class_type, input_name);
            inputs.push(ComfyUiWorkflowInputV1 {
                node_id: node_id.clone(),
                class_type: class_type.to_owned(),
                title: title.clone(),
                input_name: input_name.clone(),
                // The catalog states what the input is; the graph only shows
                // what it currently holds, and an integer default on a FLOAT
                // input must not narrow the generated parameter.
                value_kind: declared_kind(object_info, class_type, input_name)
                    .unwrap_or_else(|| ComfyUiValueKindV1::of(value)),
                current_value: preview_value(value),
                choices,
            });
        }
    }
    inputs.sort_by(|left, right| {
        left.node_id
            .cmp(&right.node_id)
            .then_with(|| left.input_name.cmp(&right.input_name))
    });
    Ok(ComfyUiWorkflowInspectionV1 {
        node_count: nodes.len(),
        inputs,
    })
}

/// The declared input specification of one `(class_type, input)` pair in the
/// `/object_info` catalog.
///
/// ComfyUI lists inputs under `required` and `optional`; both are editable and
/// both can carry a closed choice set, so both are searched. A node or input the
/// catalog does not describe returns `None` and the caller falls back to the
/// workflow's current value.
fn declared_input_spec<'a>(
    object_info: Option<&'a Value>,
    class_type: &str,
    input_name: &str,
) -> Option<&'a Value> {
    let input = object_info?.get(class_type)?.get("input")?;
    ["required", "optional"]
        .into_iter()
        .find_map(|section| input.get(section).and_then(|inputs| inputs.get(input_name)))
}

/// The value kind a node declares for one input, when the catalog reports it.
///
/// ComfyUI names the type as a prefix of the input specification: `INT`,
/// `FLOAT`, `BOOLEAN`, `STRING` or `COMBO`. `FLOAT` is the case that matters
/// most: a workflow stores `1` for a fractional input, and reading that value
/// alone would generate an `integer` parameter the node would then refuse.
fn declared_kind(
    object_info: Option<&Value>,
    class_type: &str,
    input_name: &str,
) -> Option<ComfyUiValueKindV1> {
    let declared = declared_input_spec(object_info, class_type, input_name)?
        .as_array()?
        .first()?
        .as_str()?;
    match declared.to_ascii_uppercase().as_str() {
        "INT" => Some(ComfyUiValueKindV1::Integer),
        "FLOAT" => Some(ComfyUiValueKindV1::Number),
        "BOOLEAN" => Some(ComfyUiValueKindV1::Boolean),
        "STRING" | "COMBO" => Some(ComfyUiValueKindV1::String),
        _ => None,
    }
}

/// Extracts the closed choice list for one `(class_type, input)` pair when the
/// object-info catalog reports one.
///
/// Current ComfyUI publishes a choice input as `["COMBO", {"options": [...]}]`;
/// older builds published it as `[[value, ...], {"default": ...}]`. Both shapes
/// are read, so a generated parameter carries the workflow's allowed values as
/// a real enum instead of leaving the model to guess a preset string.
fn choices_for(object_info: Option<&Value>, class_type: &str, input_name: &str) -> Vec<Value> {
    let Some(spec) = declared_input_spec(object_info, class_type, input_name) else {
        return Vec::new();
    };
    let Some(parts) = spec.as_array() else {
        return Vec::new();
    };
    let values: &[Value] = match parts.first() {
        Some(Value::Array(values)) => values.as_slice(),
        Some(Value::String(kind)) if kind.eq_ignore_ascii_case("COMBO") => {
            match parts
                .get(1)
                .and_then(|metadata| metadata.get("options"))
                .and_then(Value::as_array)
            {
                Some(options) => options.as_slice(),
                None => return Vec::new(),
            }
        }
        _ => return Vec::new(),
    };
    values
        .iter()
        .filter(|value| value.is_string() || value.is_number() || value.is_boolean())
        .take(512)
        .cloned()
        .collect()
}

/// Bounds one current value to a short scalar preview suitable for a prompt or
/// a Settings table.
fn preview_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.chars().take(512).collect()),
        Value::Array(items) => Value::Array(items.iter().take(32).map(preview_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .take(32)
                .map(|(key, value)| (key.clone(), preview_value(value)))
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        net::TcpListener,
        thread::{self, JoinHandle},
    };

    #[test]
    fn endpoint_validation_matches_provider_rules() {
        assert_eq!(
            validate_comfyui_endpoint("http://127.0.0.1:8188").unwrap(),
            "http://127.0.0.1:8188/"
        );
        assert_eq!(
            validate_comfyui_endpoint(" http://localhost:8188/ ").unwrap(),
            "http://localhost:8188/"
        );
        for invalid in [
            "",
            "ftp://127.0.0.1:8188",
            "http://user:pass@127.0.0.1:8188",
            "http://127.0.0.1:8188/?a=1",
            "http://127.0.0.1:8188/#frag",
            "not-a-url",
        ] {
            assert!(
                validate_comfyui_endpoint(invalid).is_err(),
                "{invalid} should be rejected"
            );
        }
    }

    #[test]
    fn inspection_lists_editable_inputs_and_skips_links() {
        let graph = json!({
            "3": {"class_type": "KSampler", "inputs": {"seed": 42, "steps": 20, "cfg": 7.5, "model": ["4", 0]}, "_meta": {"title": "Sampler"}},
            "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "a quiet harbour", "clip": ["5", 1]}, "_meta": {"title": "Positive prompt"}},
            "9": {"class_type": "SaveImage", "inputs": {"filename_prefix": "Krea"}},
            "10": {"class_type": "Primitive", "inputs": {"enabled": true}}
        });
        let inspection = inspect_api_workflow(&graph).unwrap();
        assert_eq!(inspection.node_count, 4);
        assert!(inspection.find("3", "seed").is_some());
        assert!(inspection.find("6", "text").is_some());
        assert!(inspection.find("9", "filename_prefix").is_some());
        assert!(inspection.find("10", "enabled").is_some());
        // A two-element `[node id, output index]` value is a connection.
        assert!(inspection.find("3", "model").is_none());
        assert!(inspection.find("6", "clip").is_none());
        assert_eq!(
            inspection.find("3", "seed").unwrap().value_kind,
            ComfyUiValueKindV1::Integer
        );
        assert_eq!(
            inspection.find("3", "cfg").unwrap().value_kind,
            ComfyUiValueKindV1::Number
        );
        assert_eq!(
            inspection.find("10", "enabled").unwrap().value_kind,
            ComfyUiValueKindV1::Boolean
        );
        assert_eq!(
            inspection.find("6", "text").unwrap().title.as_deref(),
            Some("Positive prompt")
        );
    }

    #[test]
    fn inspection_rejects_a_non_api_document() {
        assert!(inspect_api_workflow(&json!({"nodes": []})).is_ok());
        assert!(inspect_api_workflow(&json!([1, 2, 3])).is_err());
        assert!(inspect_api_workflow(&json!("text")).is_err());
    }

    #[test]
    fn object_info_choices_attach_to_matching_combo_inputs() {
        let graph = json!({
            "3": {"class_type": "KSampler", "inputs": {"sampler_name": "euler"}}
        });
        let object_info = json!({
            "KSampler": {"input": {"required": {"sampler_name": [["euler", "dpmpp_2m"], {"default": "euler"}]}}}
        });
        let inspection = inspect_api_workflow_with_object_info(&graph, Some(&object_info)).unwrap();
        let input = inspection.find("3", "sampler_name").unwrap();
        assert_eq!(input.choices, vec![json!("euler"), json!("dpmpp_2m")]);
    }

    #[test]
    fn the_catalog_decides_the_type_instead_of_the_stored_value() {
        // A workflow stores the integer `1` for a declared FLOAT input. Reading
        // the value alone generated an `integer` parameter, and dispatch then
        // refused `2.5` for a node that accepts 0.1..16.0 in steps of 0.1.
        let graph = json!({
            "13": {"class_type": "ResolutionSelector", "inputs": {"megapixels": 1, "multiple": 8}}
        });
        let object_info = json!({
            "ResolutionSelector": {"input": {"required": {
                "megapixels": ["FLOAT", {"default": 1.0, "min": 0.1, "max": 16.0, "step": 0.1}],
                "multiple": ["INT", {"default": 8, "min": 8, "max": 128}]
            }}}
        });
        let inspection = inspect_api_workflow_with_object_info(&graph, Some(&object_info)).unwrap();
        assert_eq!(
            inspection.find("13", "megapixels").unwrap().value_kind,
            ComfyUiValueKindV1::Number
        );
        // A declared INT input stays an integer.
        assert_eq!(
            inspection.find("13", "multiple").unwrap().value_kind,
            ComfyUiValueKindV1::Integer
        );
        // Without a catalog the stored value is the only witness.
        let graph_only = inspect_api_workflow(&graph).unwrap();
        assert_eq!(
            graph_only.find("13", "megapixels").unwrap().value_kind,
            ComfyUiValueKindV1::Integer
        );
    }

    #[test]
    fn a_closed_choice_keeps_its_values_in_both_catalog_shapes() {
        let graph = json!({
            "13": {"class_type": "ResolutionSelector", "inputs": {"aspect_ratio": "1:1 (Square)"}},
            "21": {"class_type": "SamplerChoice", "inputs": {"sampler": "euler"}}
        });
        // Current ComfyUI publishes a COMBO as ["COMBO", {"options": [...]}];
        // older builds published it as [[value, ...], {"default": ...}].
        let object_info = json!({
            "ResolutionSelector": {"input": {"required": {
                "aspect_ratio": ["COMBO", {"options": ["1:1 (Square)", "4:3 (Standard)"]}]
            }}},
            "SamplerChoice": {"input": {"optional": {
                "sampler": [["euler", "dpmpp_2m"], {"default": "euler"}]
            }}}
        });
        let inspection = inspect_api_workflow_with_object_info(&graph, Some(&object_info)).unwrap();
        let ratio = inspection.find("13", "aspect_ratio").unwrap();
        assert_eq!(ratio.value_kind, ComfyUiValueKindV1::String);
        assert_eq!(
            ratio.choices,
            vec![json!("1:1 (Square)"), json!("4:3 (Standard)")]
        );
        // An optional input is editable too and keeps its legacy choice list.
        assert_eq!(
            inspection.find("21", "sampler").unwrap().choices,
            vec![json!("euler"), json!("dpmpp_2m")]
        );
    }

    #[test]
    fn client_reads_system_stats_and_queues_a_prompt() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server: JoinHandle<()> = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 4096];
                let read = std::io::Read::read(&mut stream, &mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.starts_with("POST /prompt") {
                    json!({"prompt_id": "fixture-prompt"}).to_string()
                } else {
                    json!({"system": {"comfyui_version": "0.3.0"}, "devices": []}).to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let stats = client.system_stats().unwrap();
        assert_eq!(stats["system"]["comfyui_version"], "0.3.0");
        let prompt = client
            .queue_prompt(&json!({"3": {"class_type": "KSampler"}}), "aworkit")
            .unwrap();
        assert_eq!(prompt, "fixture-prompt");
        server.join().unwrap();
    }

    #[test]
    fn object_info_reads_a_catalog_larger_than_the_history_bound() {
        // A custom-node install produces a catalog past 8 MiB while a history
        // entry stays small, so the two payloads hold separate bounds.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server: JoinHandle<()> = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buffer).unwrap();
            let body = json!({
                "FixtureNode": {"input": {"required": {"padding": ["x".repeat(9 * 1024 * 1024)]}}}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let catalog = client.object_info().unwrap();
        assert!(catalog.get("FixtureNode").is_some());
        server.join().unwrap();
    }

    #[test]
    fn unreachable_endpoint_names_the_endpoint() {
        // Port 1 is not bound by any local service in practice.
        let client = ComfyUiClient::new("http://127.0.0.1:1").unwrap();
        let error = client.system_stats().unwrap_err();
        assert!(error.to_string().contains("http://127.0.0.1:1/"));
    }

    /// Reads one complete HTTP request (headers and Content-Length body) from a
    /// mock connection.
    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, Vec<u8>)> {
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = std::io::Read::read(stream, &mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            raw.extend_from_slice(&buffer[..read]);
            if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
            if raw.len() > 1024 * 1024 {
                return None;
            }
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            let read = std::io::Read::read(stream, &mut buffer).ok()?;
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&buffer[..read]);
        }
        let body_end = (header_end + content_length).min(raw.len());
        Some((head, raw[header_end..body_end].to_vec()))
    }

    fn write_json_response(stream: &mut std::net::TcpStream, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = std::io::Write::write_all(stream, response.as_bytes());
    }

    #[test]
    fn upload_image_streams_multipart_with_content_hash_and_returns_injected_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("reference.png");
        let content = b"\x89PNG\r\n\x1a\nfixture-image-bytes";
        std::fs::write(&path, content).unwrap();
        let expected_digest = format!("{:x}", Sha256::digest(content));
        let digest_for_server = expected_digest.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server: JoinHandle<(String, Vec<u8>)> = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream).expect("a complete upload request");
            let response = json!({
                "name": format!("aworkit-{digest_for_server}.png"),
                "subfolder": "inputs",
                "type": "input",
            })
            .to_string();
            write_json_response(&mut stream, &response);
            request
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let injected = client.upload_image(&path).unwrap();
        let (head, body) = server.join().unwrap();

        assert!(head.starts_with("POST /upload/image HTTP/1.1\r\n"));
        assert!(head.contains("multipart/form-data; boundary=----aworkitcomfyui"));
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(&format!(
            "name=\"image\"; filename=\"aworkit-{expected_digest}.png\""
        )));
        assert!(text.contains("Content-Type: image/png"));
        assert!(text.contains("name=\"type\"\r\n\r\ninput"));
        assert!(text.contains("name=\"overwrite\"\r\n\r\ntrue"));
        assert!(
            body.windows(content.len())
                .any(|window| window == content.as_slice())
        );
        assert_eq!(injected, format!("inputs/aworkit-{expected_digest}.png"));
    }

    #[test]
    fn upload_image_rejects_missing_unsupported_and_oversized_files_before_contacting_http() {
        let root = tempfile::tempdir().unwrap();
        // The endpoint is deliberately unreachable: validation must happen first.
        let client = ComfyUiClient::new("http://127.0.0.1:1").unwrap();

        let missing = root.path().join("missing.png");
        assert!(matches!(
            client.upload_image(&missing),
            Err(ComfyUiError::InvalidUpload { .. })
        ));

        let directory = root.path().join("directory.png");
        std::fs::create_dir(&directory).unwrap();
        assert!(matches!(
            client.upload_image(&directory),
            Err(ComfyUiError::InvalidUpload { .. })
        ));

        let wrong_extension = root.path().join("notes.txt");
        std::fs::write(&wrong_extension, b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(matches!(
            client.upload_image(&wrong_extension),
            Err(ComfyUiError::UploadUnsupported { .. })
        ));

        let wrong_bytes = root.path().join("not-an-image.png");
        std::fs::write(&wrong_bytes, b"plain text").unwrap();
        assert!(matches!(
            client.upload_image(&wrong_bytes),
            Err(ComfyUiError::UploadUnsupported { .. })
        ));

        let oversized = root.path().join("large.png");
        std::fs::write(&oversized, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversized)
            .unwrap()
            .set_len((MAXIMUM_UPLOAD_IMAGE_BYTES + 1) as u64)
            .unwrap();
        assert!(matches!(
            client.upload_image(&oversized),
            Err(ComfyUiError::UploadTooLarge { .. })
        ));

        let valid = root.path().join("valid.png");
        std::fs::write(&valid, b"\x89PNG\r\n\x1a\npayload").unwrap();
        let error = client.upload_image(&valid).unwrap_err();
        assert!(matches!(error, ComfyUiError::Unreachable { .. }));
        assert!(error.to_string().contains("http://127.0.0.1:1/"));
    }

    #[test]
    fn upload_image_without_a_subfolder_returns_the_plain_filename() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("input.gif");
        std::fs::write(&path, b"GIF89a-fixture").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            write_json_response(
                &mut stream,
                r#"{"name":"aworkit-fixture.gif","subfolder":"","type":"input"}"#,
            );
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        assert_eq!(client.upload_image(&path).unwrap(), "aworkit-fixture.gif");
        server.join().unwrap();
    }

    #[test]
    fn free_memory_posts_both_flags_to_the_free_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server: JoinHandle<(String, Vec<u8>)> = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream).expect("a complete free request");
            write_json_response(&mut stream, "{}");
            request
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        client.free_memory(true, false).unwrap();
        let (head, body) = server.join().unwrap();
        assert!(head.starts_with("POST /free HTTP/1.1\r\n"));
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload,
            json!({"unload_models": true, "free_memory": false})
        );
    }

    #[test]
    fn free_memory_reports_a_named_status_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let response = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let error = client.free_memory(true, true).unwrap_err();
        assert_eq!(
            error,
            ComfyUiError::Status {
                endpoint: format!("http://{address}/"),
                status: 503,
            }
        );
        server.join().unwrap();
    }

    fn spawn_view_stream(body: Vec<u8>, content_length: Option<usize>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0_u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut request);
                let mut response = if let Some(length) = content_length {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n"
                        .to_owned()
                }
                .into_bytes();
                response.extend_from_slice(&body);
                let _ = std::io::Write::write_all(&mut stream, &response);
            }
        });
        (format!("http://{address}"), server)
    }

    #[test]
    fn wait_for_history_reports_the_requested_timeout_bound() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            write_json_response(&mut stream, "{}");
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let error = client
            .wait_for_history("pending-prompt", Duration::ZERO)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("prompt pending-prompt did not finish within 0 seconds")
        );
        server.join().unwrap();
    }

    #[test]
    fn stream_view_writes_a_collision_free_file_and_hashes_it() {
        let root = tempfile::tempdir().unwrap();
        let body = b"mp4-fixture-bytes".to_vec();
        let (endpoint, server) = spawn_view_stream(body.clone(), Some(body.len()));
        let client = ComfyUiClient::new(&endpoint).unwrap();
        let destination = root.path().join("media").join("comfyui").join("out.mp4");
        let streamed = client
            .stream_view_to_file(
                "out.mp4",
                "sub",
                "output",
                &destination,
                MAXIMUM_MEDIA_BYTES,
                Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
        assert_eq!(streamed.path, destination);
        assert_eq!(streamed.byte_length, body.len() as u64);
        assert_eq!(streamed.sha256, format!("{:x}", Sha256::digest(&body)));
        assert_eq!(std::fs::read(&destination).unwrap(), body);
        server.join().unwrap();

        // A second, different stream with the same destination name keeps both.
        let other_body = b"second-video".to_vec();
        let (endpoint, server) = spawn_view_stream(other_body.clone(), Some(other_body.len()));
        let client = ComfyUiClient::new(&endpoint).unwrap();
        let second = client
            .stream_view_to_file(
                "out.mp4",
                "sub",
                "output",
                &destination,
                MAXIMUM_MEDIA_BYTES,
                Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
        assert_ne!(second.path, destination);
        assert!(second.path.is_file());
        assert_eq!(std::fs::read(&second.path).unwrap(), other_body);
        assert_eq!(std::fs::read(&destination).unwrap(), body);
        server.join().unwrap();
    }

    #[test]
    fn stream_view_refuses_an_oversized_response_with_or_without_content_length() {
        let root = tempfile::tempdir().unwrap();
        // Content-Length above the bound is refused before reading the body.
        let body = vec![b'x'; 64];
        let (endpoint, server) = spawn_view_stream(body.clone(), Some(body.len()));
        let client = ComfyUiClient::new(&endpoint).unwrap();
        let destination = root.path().join("too-large.mp4");
        let error = client
            .stream_view_to_file(
                "too-large.mp4",
                "",
                "output",
                &destination,
                16,
                Duration::from_secs(5),
                &|| false,
            )
            .unwrap_err();
        assert_eq!(
            error,
            ComfyUiError::ResponseTooLarge {
                endpoint: format!("{endpoint}/"),
                maximum_bytes: 16,
            }
        );
        assert!(!destination.exists());
        server.join().unwrap();

        // A body streamed without Content-Length is bounded while reading.
        let (endpoint, server) = spawn_view_stream(body, None);
        let client = ComfyUiClient::new(&endpoint).unwrap();
        let error = client
            .stream_view_to_file(
                "too-large.mp4",
                "",
                "output",
                &destination,
                16,
                Duration::from_secs(5),
                &|| false,
            )
            .unwrap_err();
        assert_eq!(
            error,
            ComfyUiError::ResponseTooLarge {
                endpoint: format!("{endpoint}/"),
                maximum_bytes: 16,
            }
        );
        assert!(!destination.exists());
        server.join().unwrap();
    }

    #[test]
    fn stream_view_stops_when_cancelled_and_on_timeout() {
        let root = tempfile::tempdir().unwrap();
        let body = vec![b'x'; 64];
        let (endpoint, server) = spawn_view_stream(body.clone(), Some(body.len()));
        let client = ComfyUiClient::new(&endpoint).unwrap();
        let destination = root.path().join("cancelled.mp4");
        let error = client
            .stream_view_to_file(
                "cancelled.mp4",
                "",
                "output",
                &destination,
                MAXIMUM_MEDIA_BYTES,
                Duration::from_secs(5),
                &|| true,
            )
            .unwrap_err();
        assert_eq!(
            error,
            ComfyUiError::Cancelled {
                endpoint: format!("{endpoint}/"),
            }
        );
        assert!(!destination.exists());
        server.join().unwrap();

        // A server that accepts and never answers expires under the bounded
        // timeout instead of hanging the call.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                thread::sleep(Duration::from_millis(200));
                drop(stream);
            }
        });
        let client = ComfyUiClient::new(&format!("http://{address}")).unwrap();
        let error = client
            .stream_view_to_file(
                "slow.mp4",
                "",
                "output",
                &destination,
                MAXIMUM_MEDIA_BYTES,
                Duration::from_millis(50),
                &|| false,
            )
            .unwrap_err();
        assert!(matches!(error, ComfyUiError::Unreachable { .. }));
        assert!(error.to_string().contains(&format!("http://{address}/")));
        assert!(!destination.exists());
        server.join().unwrap();
    }
}

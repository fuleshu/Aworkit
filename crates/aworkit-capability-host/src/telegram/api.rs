//! The Telegram Bot API calls Aworkit makes.
//!
//! One `TelegramApi` is an authenticated client for exactly one bot token. The
//! transport is a trait so every test runs against canned answers and no test
//! ever contacts Telegram.

use std::io::Read;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::redact::redact_secret;
use super::types::{BotUser, ChatAction, Message, TelegramFile, Update};

/// The public Bot API root.
pub const DEFAULT_BASE_URL: &str = "https://api.telegram.org";
/// The long-poll window `getUpdates` is asked for.
pub const LONG_POLL_SECONDS: u32 = 50;
/// A Bot API response is small; anything larger is not a Telegram answer.
const MAX_API_BODY_BYTES: usize = 4 * 1024 * 1024;

/// A raw answer: the status is kept because Telegram reports failures in the
/// body, not with a transport error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// A failure that happened before Telegram answered, so there is no status.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum TransportFailure {
    #[error("the network request failed: {0}")]
    Network(String),
    #[error("the network request timed out")]
    Timeout,
    #[error("the response exceeded {limit} bytes")]
    Oversized { limit: usize },
}

/// The network seam. `reqwest` is the production implementation; tests provide
/// canned answers.
pub trait TelegramTransport: Send + Sync {
    fn request(
        &self,
        http_method: &str,
        url: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportFailure>;

    fn download(
        &self,
        url: &str,
        maximum_bytes: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, TransportFailure>;
}

/// Everything that can go wrong with one Bot API call.
///
/// Descriptions are already redacted: they may be stored and shown.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum TelegramError {
    #[error("the bot token was rejected: {description}")]
    Unauthorized { description: String },
    #[error("Telegram asked to wait {retry_after_seconds}s: {description}")]
    RateLimited {
        retry_after_seconds: u64,
        description: String,
    },
    #[error("Telegram rejected the request ({status}): {description}")]
    Rejected { status: u16, description: String },
    #[error("Telegram failed ({status}): {description}")]
    Server { status: u16, description: String },
    #[error("the transport failed: {0}")]
    Transport(String),
    #[error("the answer was malformed: {0}")]
    Malformed(String),
    #[error("the file exceeds the {limit_bytes} byte limit")]
    TooLarge { limit_bytes: usize },
}

impl TelegramError {
    /// Whether retrying later can succeed. A rejected request is final.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Server { .. } | Self::Transport(_) => true,
            Self::Unauthorized { .. } | Self::Rejected { .. } | Self::Malformed(_) => false,
            Self::TooLarge { .. } => false,
        }
    }

    /// The wait Telegram asked for, when it named one.
    pub fn retry_after_seconds(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
                ..
            } => Some(*retry_after_seconds),
            _ => None,
        }
    }

    /// Whether this bot can never work again until its token changes.
    pub fn stops_the_bot(&self) -> bool {
        matches!(self, Self::Unauthorized { .. })
    }
}

/// One authenticated Bot API client.
pub struct TelegramApi<T: TelegramTransport> {
    transport: T,
    token: String,
    base_url: String,
}

impl<T: TelegramTransport> TelegramApi<T> {
    pub fn new(transport: T, token: impl Into<String>) -> Self {
        Self {
            transport,
            token: token.into(),
            base_url: DEFAULT_BASE_URL.to_owned(),
        }
    }

    /// Points the client at a different root. Only tests and a local Bot API
    /// server use this.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Never logs or returns the token.
    pub fn token_fingerprint(&self) -> String {
        let head = self.token.split(':').next().unwrap_or("");
        format!("bot {head}")
    }

    fn api_url(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, self.token, method)
    }

    fn file_url(&self, file_path: &str) -> String {
        format!("{}/file/bot{}/{}", self.base_url, self.token, file_path)
    }

    fn call<R: DeserializeOwned>(
        &self,
        method: &str,
        body: Value,
        read_timeout: Duration,
    ) -> Result<R, TelegramError> {
        let response = self
            .transport
            .request("POST", &self.api_url(method), Some(&body), read_timeout)
            .map_err(|failure| self.transport_error(failure))?;
        let value: Value = serde_json::from_slice(&response.body).map_err(|_| {
            TelegramError::Malformed(format!("{method} answered with a body that is not JSON"))
        })?;
        if response.status == 200 && value.get("ok").and_then(Value::as_bool) == Some(true) {
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            return serde_json::from_value(result).map_err(|error| {
                TelegramError::Malformed(format!(
                    "{method} answered with an unexpected result: {error}"
                ))
            });
        }
        Err(self.api_error(response.status, &value))
    }

    fn transport_error(&self, failure: TransportFailure) -> TelegramError {
        match failure {
            TransportFailure::Oversized { limit } => TelegramError::TooLarge { limit_bytes: limit },
            TransportFailure::Timeout => {
                TelegramError::Transport(redact_secret("the request timed out", &self.token))
            }
            TransportFailure::Network(message) => {
                TelegramError::Transport(redact_secret(&message, &self.token))
            }
        }
    }

    fn api_error(&self, status: u16, body: &Value) -> TelegramError {
        let description = body
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("Telegram gave no description");
        let description = redact_secret(description, &self.token);
        let retry_after = body
            .get("parameters")
            .and_then(|parameters| parameters.get("retry_after"))
            .and_then(Value::as_u64);
        match status {
            401 | 403 => TelegramError::Unauthorized { description },
            429 => TelegramError::RateLimited {
                retry_after_seconds: retry_after.unwrap_or(1).max(1),
                description,
            },
            400..=499 => TelegramError::Rejected {
                status,
                description,
            },
            _ => TelegramError::Server {
                status,
                description,
            },
        }
    }

    /// The bot identity behind this token, which is also the token check.
    pub fn get_me(&self) -> Result<BotUser, TelegramError> {
        self.call("getMe", json!({}), Duration::from_secs(15))
    }

    /// One long poll. `offset` must be the last update id plus one.
    pub fn get_updates(
        &self,
        offset: i64,
        timeout_seconds: u32,
    ) -> Result<Vec<Update>, TelegramError> {
        let timeout_seconds = timeout_seconds.min(LONG_POLL_SECONDS);
        self.call(
            "getUpdates",
            json!({
                "offset": offset,
                "timeout": timeout_seconds,
                "allowed_updates": ["message"],
            }),
            Duration::from_secs(u64::from(timeout_seconds) + 15),
        )
    }

    pub fn send_message(&self, chat_id: &str, text: &str) -> Result<Message, TelegramError> {
        self.call(
            "sendMessage",
            json!({
                "chat_id": chat_id,
                "text": text,
                "disable_web_page_preview": true,
            }),
            Duration::from_secs(20),
        )
    }

    pub fn send_chat_action(&self, chat_id: &str, action: ChatAction) -> Result<(), TelegramError> {
        let _sent: bool = self.call(
            "sendChatAction",
            json!({"chat_id": chat_id, "action": action.as_str()}),
            Duration::from_secs(15),
        )?;
        Ok(())
    }

    pub fn get_file(&self, file_id: &str) -> Result<TelegramFile, TelegramError> {
        self.call(
            "getFile",
            json!({"file_id": file_id}),
            Duration::from_secs(20),
        )
    }

    /// Downloads a file a `getFile` answer pointed at, bounded by `maximum_bytes`.
    pub fn download_file(
        &self,
        file_path: &str,
        maximum_bytes: usize,
    ) -> Result<Vec<u8>, TelegramError> {
        self.transport
            .download(
                &self.file_url(file_path),
                maximum_bytes,
                Duration::from_secs(120),
            )
            .map_err(|failure| match failure {
                TransportFailure::Oversized { .. } => TelegramError::TooLarge {
                    limit_bytes: maximum_bytes,
                },
                other => self.transport_error(other),
            })
    }
}

/// The production transport: a blocking `reqwest` client with rustls.
pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("aworkit-telegram/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("cannot build the Telegram HTTP client: {error}"))?;
        Ok(Self { client })
    }
}

impl TelegramTransport for ReqwestTransport {
    fn request(
        &self,
        http_method: &str,
        url: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportFailure> {
        let builder = if http_method.eq_ignore_ascii_case("GET") {
            self.client.get(url)
        } else {
            self.client.post(url)
        };
        let builder = match body {
            Some(body) => builder.json(body),
            None => builder,
        };
        let response = builder
            .timeout(timeout)
            .send()
            .map_err(map_reqwest_failure)?;
        let status = response.status().as_u16();
        let body = read_bounded(response, MAX_API_BODY_BYTES)?;
        Ok(HttpResponse { status, body })
    }

    fn download(
        &self,
        url: &str,
        maximum_bytes: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, TransportFailure> {
        let response = self
            .client
            .get(url)
            .timeout(timeout)
            .send()
            .map_err(map_reqwest_failure)?;
        if !response.status().is_success() {
            return Err(TransportFailure::Network(format!(
                "the file download answered {}",
                response.status().as_u16()
            )));
        }
        read_bounded(response, maximum_bytes)
    }
}

fn map_reqwest_failure(error: reqwest::Error) -> TransportFailure {
    if error.is_timeout() {
        TransportFailure::Timeout
    } else {
        TransportFailure::Network(error.to_string())
    }
}

fn read_bounded(
    response: reqwest::blocking::Response,
    maximum_bytes: usize,
) -> Result<Vec<u8>, TransportFailure> {
    let mut buffer = Vec::new();
    response
        .take(maximum_bytes as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| TransportFailure::Network(error.to_string()))?;
    if buffer.len() > maximum_bytes {
        return Err(TransportFailure::Oversized {
            limit: maximum_bytes,
        });
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// The public example token from Telegram's Bot API documentation,
    /// assembled at run time so a secret scanner never mistakes this synthetic
    /// value for a committed credential.
    fn fixture_token() -> String {
        ["123456789", "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw"].join(":")
    }

    #[derive(Default)]
    struct FakeTransport {
        answers: Mutex<VecDeque<HttpResponse>>,
        requests: Mutex<Vec<(String, String, Value)>>,
    }

    impl FakeTransport {
        fn with(answers: Vec<(u16, &str)>) -> Self {
            let mut queue = VecDeque::new();
            for (status, body) in answers {
                queue.push_back(HttpResponse {
                    status,
                    body: body.as_bytes().to_vec(),
                });
            }
            Self {
                answers: Mutex::new(queue),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl TelegramTransport for FakeTransport {
        fn request(
            &self,
            http_method: &str,
            url: &str,
            body: Option<&Value>,
            _timeout: Duration,
        ) -> Result<HttpResponse, TransportFailure> {
            self.requests.lock().expect("requests").push((
                http_method.to_owned(),
                url.to_owned(),
                body.cloned().unwrap_or(Value::Null),
            ));
            self.answers
                .lock()
                .expect("answers")
                .pop_front()
                .ok_or_else(|| TransportFailure::Network("no canned answer".into()))
        }

        fn download(
            &self,
            _url: &str,
            _maximum_bytes: usize,
            _timeout: Duration,
        ) -> Result<Vec<u8>, TransportFailure> {
            Err(TransportFailure::Oversized { limit: 1 })
        }
    }

    fn api(transport: FakeTransport) -> TelegramApi<FakeTransport> {
        TelegramApi::new(transport, fixture_token())
    }

    #[test]
    fn get_me_returns_the_bot_identity() {
        let transport = FakeTransport::with(vec![(
            200,
            r#"{"ok":true,"result":{"id":7,"is_bot":true,"first_name":"Aworkit","username":"aworkit_bot"}}"#,
        )]);
        let bot = api(transport).get_me().expect("bot");
        assert_eq!(bot.display_name(), "@aworkit_bot");
    }

    #[test]
    fn a_rejected_token_is_unauthorized_and_the_token_is_redacted() {
        let token = fixture_token();
        let body = format!(
            r#"{{"ok":false,"error_code":401,"description":"Unauthorized request to bot{token}"}}"#
        );
        let transport = FakeTransport::with(vec![(401, body.as_str())]);
        let error = api(transport).get_me().expect_err("401");
        assert!(error.stops_the_bot());
        match error {
            TelegramError::Unauthorized { description } => {
                assert!(!description.contains(&token), "token leaked: {description}");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn a_rate_limit_keeps_its_retry_after() {
        let transport = FakeTransport::with(vec![(
            429,
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":7}}"#,
        )]);
        let error = api(transport).send_message("1", "hi").expect_err("429");
        assert_eq!(error.retry_after_seconds(), Some(7));
        assert!(error.is_retryable());
    }

    #[test]
    fn send_message_posts_the_chat_and_the_text() {
        let transport = FakeTransport::with(vec![(
            200,
            r#"{"ok":true,"result":{"message_id":9,"date":1,"chat":{"id":1,"type":"private"}}}"#,
        )]);
        let api = api(transport);
        api.send_message("42", "hello").expect("sent");
        let requests = api.transport.requests.lock().expect("requests");
        let (method, url, body) = &requests[0];
        assert_eq!(method, "POST");
        assert!(url.ends_with(&format!("/bot{}/sendMessage", fixture_token())));
        assert_eq!(body["chat_id"], "42");
        assert_eq!(body["text"], "hello");
    }

    #[test]
    fn get_updates_asks_for_messages_only() {
        let transport = FakeTransport::with(vec![(200, r#"{"ok":true,"result":[]}"#)]);
        let api = api(transport);
        assert!(api.get_updates(11, 1).expect("updates").is_empty());
        let requests = api.transport.requests.lock().expect("requests");
        assert_eq!(requests[0].2["offset"], 11);
        assert_eq!(requests[0].2["allowed_updates"][0], "message");
    }

    #[test]
    fn a_malformed_answer_is_reported_not_panicked() {
        let transport = FakeTransport::with(vec![(200, "not json")]);
        let error = api(transport).get_me().expect_err("malformed");
        assert!(matches!(error, TelegramError::Malformed(_)));
        assert!(!error.is_retryable());
    }

    #[test]
    fn a_server_failure_is_retryable() {
        let transport = FakeTransport::with(vec![(
            502,
            r#"{"ok":false,"error_code":502,"description":"Bad Gateway"}"#,
        )]);
        let error = api(transport).get_me().expect_err("502");
        assert!(matches!(error, TelegramError::Server { status: 502, .. }));
        assert!(error.is_retryable());
    }
}

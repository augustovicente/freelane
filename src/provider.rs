//! The provider layer: one OpenAI-compatible HTTP transport.
//!
//! A vendor only differs in how it authenticates and how it defines "free";
//! both are in [`ProviderSpec`]. `map_error` is a single table for every
//! provider, because the failure surface is the protocol's, not the vendor's.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use futures_util::{Stream, TryStreamExt};
use serde_json::Value;

use crate::model::{UpstreamModel, parse_model_list};
use crate::spec::{AuthStrategy, ProviderSpec};

const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(8);
const HEADERS_TIMEOUT: Duration = Duration::from_secs(120);
const FULL_BODY_TIMEOUT: Duration = Duration::from_secs(300);

pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

/// The minimal request shape M1 proxies. The body is kept as JSON so tool
/// definitions are never lossily reserialized.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub body: Value,
}

impl ChatRequest {
    pub fn stream(&self) -> bool {
        self.body
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

pub struct ChatResponse {
    pub status: StatusCode,
    pub content_type: Option<String>,
    /// Response headers, kept for quota reconciliation (`limits.headers`).
    pub headers: HeaderMap,
    pub body: ChatBody,
}

pub enum ChatBody {
    /// Already-complete body, passed through byte for byte.
    Full(Bytes),
    /// Upstream SSE bytes, passed through without re-encoding.
    Stream(ByteStream),
}

/// The closed set of upstream failures. Everything a provider can return is
/// collapsed into one of these six kinds (plus M1's explicit `Unimplemented`).
#[derive(Debug, Clone, thiserror::Error)]
pub enum UpstreamError {
    #[error("rate limited by upstream{}", match .retry_after {
        Some(duration) => format!(" (retry after {}s)", duration.as_secs()),
        None => String::new(),
    })]
    RateLimit { retry_after: Option<Duration> },

    #[error("upstream authentication failed: {message}")]
    Auth { message: String },

    #[error("upstream quota or entitlement exhausted: {message}")]
    Quota { message: String },

    #[error("upstream rejected the request: {message}")]
    BadRequest { message: String },

    #[error("upstream model not found: {message}")]
    NotFound { message: String },

    #[error("upstream server error: {message}")]
    Server { message: String },

    #[error("upstream network error: {message}")]
    Network { message: String },

    #[error("{0}")]
    Unimplemented(String),
}

impl UpstreamError {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimit { retry_after } => *retry_after,
            _ => None,
        }
    }

    /// The HTTP status this failure came from, for the health ledger.
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::RateLimit { .. } => Some(429),
            Self::Auth { .. } => Some(401),
            Self::Quota { .. } => Some(402),
            Self::BadRequest { .. } => Some(400),
            Self::NotFound { .. } => Some(404),
            Self::Server { .. } => Some(500),
            Self::Network { .. } | Self::Unimplemented(_) => None,
        }
    }
}

/// The provider seam M3 grows into. Methods return boxed futures so the trait
/// stays object-safe without pulling in an async-trait crate.
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn spec(&self) -> &ProviderSpec;
    fn list_models(&self) -> ProviderFuture<'_, Result<Vec<UpstreamModel>, UpstreamError>>;
    fn chat(&self, request: ChatRequest)
    -> ProviderFuture<'_, Result<ChatResponse, UpstreamError>>;

    /// One table for every vendor.
    fn map_error(
        &self,
        status: StatusCode,
        retry_after: Option<Duration>,
        body: &str,
    ) -> UpstreamError {
        map_upstream_error(status, retry_after, body)
    }
}

pub fn build_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(format!("lanemux/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
}

pub struct HttpProvider {
    spec: ProviderSpec,
    client: reqwest::Client,
}

impl HttpProvider {
    pub fn new(spec: ProviderSpec, client: reqwest::Client) -> Self {
        Self { spec, client }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{}", self.spec.base_url.trim_end_matches('/'), path)
    }

    fn request(
        &self,
        mut builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, UpstreamError> {
        let mut builder = match &self.spec.auth {
            AuthStrategy::None => builder,
            AuthStrategy::Bearer(secret) => builder.bearer_auth(secret.expose()),
            AuthStrategy::Resolved(secret) => builder.bearer_auth(secret.expose()),
            AuthStrategy::Header(headers) => {
                for (name, value) in headers {
                    builder = builder.header(name, value);
                }
                builder
            }
            AuthStrategy::GitHubCopilot { .. } => {
                return Err(UpstreamError::Unimplemented(
                    "GitHub Copilot token exchange is not implemented yet (M1); \
                     configure a normal bearer provider for now"
                        .to_owned(),
                ));
            }
        };

        for (name, value) in &self.spec.headers {
            builder = builder.header(name, value);
        }
        Ok(builder)
    }

    async fn list_models_inner(&self) -> Result<Vec<UpstreamModel>, UpstreamError> {
        let url = self.endpoint("models");
        let builder = self.request(self.client.get(&url))?;

        let response = tokio::time::timeout(MODEL_LIST_TIMEOUT, builder.send())
            .await
            .map_err(|_| UpstreamError::Network {
                message: format!(
                    "GET {url} timed out after {}s",
                    MODEL_LIST_TIMEOUT.as_secs()
                ),
            })?
            .map_err(|error| UpstreamError::Network {
                message: format!("GET {url}: {error}"),
            })?;

        let status = response.status();
        let retry_after = retry_after(response.headers());
        let body = response
            .bytes()
            .await
            .map_err(|error| UpstreamError::Network {
                message: format!("GET {url}: could not read body: {error}"),
            })?;
        let body = String::from_utf8_lossy(&body);

        if !status.is_success() {
            return Err(map_upstream_error(status, retry_after, &body));
        }

        parse_model_list(&body).map_err(|message| UpstreamError::Server {
            message: format!("GET {url} returned an unexpected catalog: {message}"),
        })
    }

    async fn chat_inner(&self, request: ChatRequest) -> Result<ChatResponse, UpstreamError> {
        let url = self.endpoint("chat/completions");
        let builder = self.request(self.client.post(&url))?.json(&request.body);

        let response = tokio::time::timeout(HEADERS_TIMEOUT, builder.send())
            .await
            .map_err(|_| UpstreamError::Network {
                message: format!("POST {url} timed out waiting for response headers"),
            })?
            .map_err(|error| UpstreamError::Network {
                message: format!("POST {url}: {error}"),
            })?;

        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let response_headers = response.headers().clone();

        if !status.is_success() {
            let retry_after = retry_after(response.headers());
            let body = response
                .bytes()
                .await
                .map_err(|error| UpstreamError::Network {
                    message: format!("POST {url}: could not read error body: {error}"),
                })?;
            let body = String::from_utf8_lossy(&body);
            return Err(map_upstream_error(status, retry_after, &body));
        }

        if request.stream() {
            // The reqwest response owns the connection. Dropping this stream
            // drops that response, which cancels the upstream request; that is
            // how a client disconnect propagates without re-encoding bytes.
            let stream = response
                .bytes_stream()
                .map_err(|error| io::Error::other(error.to_string()));
            Ok(ChatResponse {
                status,
                content_type,
                headers: response_headers,
                body: ChatBody::Stream(Box::pin(stream)),
            })
        } else {
            let bytes = tokio::time::timeout(FULL_BODY_TIMEOUT, response.bytes())
                .await
                .map_err(|_| UpstreamError::Network {
                    message: format!("POST {url} timed out reading the response body"),
                })?
                .map_err(|error| UpstreamError::Network {
                    message: format!("POST {url}: could not read body: {error}"),
                })?;
            Ok(ChatResponse {
                status,
                content_type,
                headers: response_headers,
                body: ChatBody::Full(bytes),
            })
        }
    }
}

impl Provider for HttpProvider {
    fn id(&self) -> &str {
        &self.spec.id
    }

    fn spec(&self) -> &ProviderSpec {
        &self.spec
    }

    fn list_models(&self) -> ProviderFuture<'_, Result<Vec<UpstreamModel>, UpstreamError>> {
        Box::pin(self.list_models_inner())
    }

    fn chat(
        &self,
        request: ChatRequest,
    ) -> ProviderFuture<'_, Result<ChatResponse, UpstreamError>> {
        Box::pin(self.chat_inner(request))
    }
}

/// A configured provider that exists in the config but cannot serve M1 traffic
/// yet. It is deliberately loud instead of silently falling back to `None`.
pub struct UnavailableProvider {
    spec: ProviderSpec,
    reason: String,
}

impl UnavailableProvider {
    pub fn new(spec: ProviderSpec, reason: impl Into<String>) -> Self {
        Self {
            spec,
            reason: reason.into(),
        }
    }
}

impl Provider for UnavailableProvider {
    fn id(&self) -> &str {
        &self.spec.id
    }

    fn spec(&self) -> &ProviderSpec {
        &self.spec
    }

    fn list_models(&self) -> ProviderFuture<'_, Result<Vec<UpstreamModel>, UpstreamError>> {
        Box::pin(async move { Err(UpstreamError::Unimplemented(self.reason.clone())) })
    }

    fn chat(
        &self,
        _request: ChatRequest,
    ) -> ProviderFuture<'_, Result<ChatResponse, UpstreamError>> {
        Box::pin(async move { Err(UpstreamError::Unimplemented(self.reason.clone())) })
    }
}

/// The single error-mapping table. Status codes decide the kind; the body only
/// supplies a human-readable message.
pub fn map_upstream_error(
    status: StatusCode,
    retry_after: Option<Duration>,
    body: &str,
) -> UpstreamError {
    let message = extract_error_message(body, status);
    match status.as_u16() {
        401 | 403 => UpstreamError::Auth { message },
        402 => UpstreamError::Quota { message },
        400 | 422 => UpstreamError::BadRequest { message },
        404 => UpstreamError::NotFound { message },
        429 => UpstreamError::RateLimit { retry_after },
        500..=599 => UpstreamError::Server { message },
        _ => UpstreamError::Server {
            message: format!("HTTP {}: {message}", status.as_u16()),
        },
    }
}

fn extract_error_message(body: &str, status: StatusCode) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .or_else(|| value.get("message").and_then(Value::as_str))
        {
            return truncate(message, 600);
        }
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("upstream error")
            .to_owned()
    } else {
        truncate(trimmed, 600)
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    value.chars().take(limit).collect::<String>() + "…"
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_table_covers_the_documented_status_codes() {
        assert!(matches!(
            map_upstream_error(StatusCode::TOO_MANY_REQUESTS, Some(Duration::from_secs(42)), ""),
            UpstreamError::RateLimit {
                retry_after: Some(duration)
            } if duration.as_secs() == 42
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::UNAUTHORIZED, None, ""),
            UpstreamError::Auth { .. }
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::PAYMENT_REQUIRED, None, ""),
            UpstreamError::Quota { .. }
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::NOT_FOUND, None, ""),
            UpstreamError::NotFound { .. }
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::BAD_GATEWAY, None, ""),
            UpstreamError::Server { .. }
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::BAD_REQUEST, None, "nope"),
            UpstreamError::BadRequest { .. }
        ));
        assert!(matches!(
            map_upstream_error(StatusCode::UNPROCESSABLE_ENTITY, None, "nope"),
            UpstreamError::BadRequest { .. }
        ));
    }

    #[test]
    fn error_messages_are_extracted_from_openai_shapes() {
        let error = map_upstream_error(
            StatusCode::UNAUTHORIZED,
            None,
            r#"{"error":{"message":"invalid api key","type":"auth_error"}}"#,
        );
        assert!(error.to_string().contains("invalid api key"));
    }

    #[test]
    fn long_error_bodies_are_truncated() {
        let body = "x".repeat(10_000);
        let error = map_upstream_error(StatusCode::INTERNAL_SERVER_ERROR, None, &body);
        assert!(error.to_string().chars().count() < 700);
    }
}

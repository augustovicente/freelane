//! The front door: OpenAI-compatible routes, local bearer auth, streaming
//! passthrough and the small admin surface M1 needs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router as AxumRouter};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::catalog::{self, Catalog};
use crate::config::Config;
use crate::mode::Class;
use crate::model::Capabilities;
use crate::provider::{
    ChatBody, ChatRequest, HttpProvider, Provider, UnavailableProvider, UpstreamError, build_client,
};
use crate::router::{Decision, Excluded, RouteError, Router};
use crate::secret::Secret;
use crate::spec::{AuthStrategy, ProviderSpec};

const DECISION_HEADER: &str = "x-lanemux-decision";
const MODE_HEADER: &str = "x-lanemux-mode";
const CATALOG_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub providers: Arc<Vec<Arc<dyn Provider>>>,
    pub catalog: Arc<Catalog>,
    pub router: Arc<Router>,
    pub key: Arc<Secret>,
}

/// Load the catalog and build everything the HTTP layer needs. A dead provider
/// is recorded as unhealthy; it never prevents the gateway from starting.
pub async fn bootstrap(config: Config, key: Secret) -> anyhow::Result<AppState> {
    let client = build_client().context("building the upstream HTTP client")?;
    let providers = config
        .providers
        .iter()
        .map(|spec| build_provider(spec.clone(), client.clone()))
        .collect::<Vec<_>>();
    let catalog = catalog::discover(&providers, CATALOG_TIMEOUT).await;
    let router = Router::new(config.modes.clone(), config.router.default_mode.clone());

    Ok(AppState {
        config: Arc::new(config),
        providers: Arc::new(providers),
        catalog: Arc::new(catalog),
        router: Arc::new(router),
        key: Arc::new(key),
    })
}

fn build_provider(spec: ProviderSpec, client: reqwest::Client) -> Arc<dyn Provider> {
    if matches!(&spec.auth, AuthStrategy::GitHubCopilot { .. }) {
        return Arc::new(UnavailableProvider::new(
            spec,
            "GitHub Copilot token exchange is not implemented yet (M1); \
             provider reports unavailable instead of silently falling back",
        ));
    }

    if spec.is_local_transport() {
        let reason = if spec.id == "apple" {
            "Apple Intelligence bridge is not available yet (M4); provider reports unavailable"
        } else {
            "stdio providers are not implemented yet; use an http(s) base_url"
        };
        return Arc::new(UnavailableProvider::new(spec, reason));
    }

    Arc::new(HttpProvider::new(spec, client))
}

pub fn build_router(state: AppState) -> AxumRouter {
    AxumRouter::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/_system/health", get(health))
        .route("/_system/catalog", get(catalog))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authorize(&state, &headers)?;

    let mut data = Vec::with_capacity(
        1 + state.config.modes.len() * Class::ALL.len() + state.catalog.endpoints.len(),
    );
    data.push(virtual_model_json(
        "auto",
        &state.config.router.default_mode,
        Class::Auto,
    ));
    for mode in &state.config.modes {
        for (model_id, class) in mode.model_ids() {
            data.push(virtual_model_json(&model_id, &mode.id, class));
        }
    }

    for endpoint in &state.catalog.endpoints {
        data.push(json!({
            "id": format!("{}/{}", endpoint.provider_id, endpoint.model.id),
            "object": "model",
            "created": 0,
            "owned_by": &endpoint.provider_id,
            "lanemux": {
                "provider": &endpoint.provider_id,
                "upstream_id": &endpoint.model.id,
                "free": endpoint.free,
                "context_length": endpoint.model.context_length,
                "capabilities": capabilities_json(endpoint.model.capabilities),
            }
        }));
    }

    Ok(respond(
        Json(json!({"object": "list", "data": data})).into_response(),
        "none/none why=catalog",
    ))
}

fn virtual_model_json(id: &str, mode: &str, class: Class) -> Value {
    let requirements = class.requirements();
    json!({
        "id": id,
        "object": "model",
        "created": 0,
        "owned_by": "lanemux",
        "lanemux": {
            "virtual": true,
            "mode": mode,
            "class": class.as_str(),
            "requires": {
                "tools": requirements.tools,
                "vision": requirements.vision,
                "min_context": requirements.min_context,
            }
        }
    })
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    authorize(&state, &headers)?;

    let payload: Value = serde_json::from_slice(&body).map_err(|error| {
        ApiError::bad_request(format!("request body is not valid JSON: {error}"))
    })?;
    let object = payload
        .as_object()
        .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("request body must include a string `model`"))?;

    let header_mode = headers
        .get(MODE_HEADER)
        .and_then(|value| value.to_str().ok());

    let route_request = state
        .router
        .request(model, header_mode, &payload)
        .map_err(ApiError::from_route)?;
    let decision = state
        .router
        .choose(&route_request, &state.catalog)
        .map_err(ApiError::from_route)?;

    let provider = state
        .providers
        .iter()
        .find(|provider| provider.id() == decision.provider_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::internal(format!(
                "catalog selected provider `{}`, which is not configured",
                decision.provider_id
            ))
        })?;

    // M1 passes the body through, rewriting only the model id. Tool
    // definitions are never round-tripped through a narrower struct.
    let mut upstream_body = payload;
    if let Some(object) = upstream_body.as_object_mut() {
        object.insert("model".to_owned(), json!(decision.model_id));
    }
    let request = ChatRequest {
        body: upstream_body,
    };
    let is_stream = request.stream();

    let upstream = provider
        .chat(request)
        .await
        .map_err(|error| ApiError::from_upstream(error, &decision))?;

    let content_type = upstream.content_type.unwrap_or_else(|| {
        if is_stream {
            "text/event-stream".to_owned()
        } else {
            "application/json".to_owned()
        }
    });

    let body = match upstream.body {
        ChatBody::Full(bytes) => Body::from(bytes),
        ChatBody::Stream(stream) => Body::from_stream(stream),
    };

    let mut response = Response::new(body);
    *response.status_mut() = upstream.status;
    let response_headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        response_headers.insert(CONTENT_TYPE, value);
    }
    if is_stream {
        response_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    insert_decision(response_headers, &decision.header_value());

    Ok(response)
}

async fn health(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    authorize(&state, &headers)?;

    let providers = state
        .catalog
        .providers
        .iter()
        .map(|provider| {
            json!({
                "id": &provider.id,
                "base_url": &provider.base_url,
                "reachable": provider.reachable,
                "models": provider.model_count,
                "free_models": provider.free_count,
                "error": provider.error,
            })
        })
        .collect::<Vec<_>>();

    let healthy = state
        .catalog
        .providers
        .iter()
        .any(|provider| provider.reachable);

    Ok(respond(
        Json(json!({
            "status": if healthy { "ok" } else { "degraded" },
            "providers": providers,
        }))
        .into_response(),
        "none/none why=health",
    ))
}

async fn catalog(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    authorize(&state, &headers)?;

    let models = state
        .catalog
        .endpoints
        .iter()
        .map(|endpoint| {
            json!({
                "provider": &endpoint.provider_id,
                "id": &endpoint.model.id,
                "pinned_id": format!("{}/{}", endpoint.provider_id, endpoint.model.id),
                "free": endpoint.free,
                "context_length": endpoint.model.context_length,
                "capabilities": capabilities_json(endpoint.model.capabilities),
                "pricing": endpoint.model.pricing.map(|price| json!({
                    "prompt": price.prompt,
                    "completion": price.completion,
                })),
            })
        })
        .collect::<Vec<_>>();

    Ok(respond(
        Json(json!({"models": models})).into_response(),
        "none/none why=catalog",
    ))
}

async fn not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "not_found",
        "no such route",
        "none/none why=not-found",
    )
}

fn capabilities_json(capabilities: Capabilities) -> Value {
    json!({
        "tools": capabilities.tools,
        "vision": capabilities.vision,
        "json_schema": capabilities.json_schema,
    })
}

fn respond(mut response: Response, decision: &str) -> Response {
    insert_decision(response.headers_mut(), decision);
    response
}

fn insert_decision(headers: &mut HeaderMap, decision: &str) {
    if let Ok(value) = HeaderValue::from_str(decision) {
        headers.insert(HeaderName::from_static(DECISION_HEADER), value);
    }
}

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let provided = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| {
            let (scheme, token) = raw.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
        });

    match provided {
        Some(token)
            if !token.is_empty()
                && constant_time_eq(token.as_bytes(), state.key.expose().as_bytes()) =>
        {
            Ok(())
        }
        _ => Err(ApiError::unauthorized()),
    }
}

/// Compare without an early exit on the first differing byte.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

pub struct ApiError(Box<ApiErrorInner>);

struct ApiErrorInner {
    status: StatusCode,
    kind: &'static str,
    code: &'static str,
    message: Box<str>,
    retry_after: Option<u64>,
    decision: Box<str>,
    excluded: Option<Box<Value>>,
}

impl ApiError {
    fn new(
        status: StatusCode,
        kind: &'static str,
        code: &'static str,
        message: impl Into<String>,
        decision: impl Into<String>,
    ) -> Self {
        Self(Box::new(ApiErrorInner {
            status,
            kind,
            code,
            message: message.into().into_boxed_str(),
            retry_after: None,
            decision: decision.into().into_boxed_str(),
            excluded: None,
        }))
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request",
            message,
            "none/none why=bad-request",
        )
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "missing or invalid Authorization header; send `Authorization: Bearer $LANEMUX_KEY`",
            "none/none why=unauthorized",
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal_error",
            message,
            "none/none why=internal-error",
        )
    }

    fn from_route(error: RouteError) -> Self {
        match error {
            RouteError::UnknownModel(model) => Self::new(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "unknown_model",
                format!(
                    "unknown model `{model}`; use `auto`, a mode id, `<mode>-<class>`, \
                     or `<provider>/<model>`"
                ),
                "none/none why=unknown-model",
            ),
            RouteError::UnknownMode { name, available } => Self::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "unknown_mode",
                format!("unknown mode `{name}`; available modes: {available}"),
                "none/none why=unknown-mode",
            ),
            RouteError::NoEligible {
                model,
                mode,
                excluded,
            } => {
                let details = excluded
                    .iter()
                    .map(|entry| match &entry.model {
                        Some(model_id) => {
                            format!("{}/{model_id}: {}", entry.provider, entry.reason)
                        }
                        None => format!("{}: {}", entry.provider, entry.reason),
                    })
                    .collect::<Vec<_>>()
                    .join("; ");

                let message = if details.is_empty() {
                    format!(
                        "no eligible model for `{model}` in mode `{mode}`; \
                         no providers are configured"
                    )
                } else {
                    format!("no eligible model for `{model}` in mode `{mode}`; excluded: {details}")
                };

                let mut error = Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "no_eligible_model",
                    "no_eligible_model",
                    message,
                    "none/none why=no-eligible",
                );
                error.0.excluded = Some(Box::new(excluded_json(&excluded)));
                error
            }
        }
    }

    fn from_upstream(error: UpstreamError, decision: &Decision) -> Self {
        let decision_header = decision.header_value();
        let message = format!("{}/{}: {error}", decision.provider_id, decision.model_id);

        let (status, code) = match error {
            UpstreamError::RateLimit { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            UpstreamError::Auth { .. } => (StatusCode::BAD_GATEWAY, "upstream_auth"),
            UpstreamError::Quota { .. } => (StatusCode::BAD_GATEWAY, "upstream_quota"),
            UpstreamError::NotFound { .. } => (StatusCode::NOT_FOUND, "upstream_model_not_found"),
            UpstreamError::Server { .. } => (StatusCode::BAD_GATEWAY, "upstream_server_error"),
            UpstreamError::Network { .. } => (StatusCode::BAD_GATEWAY, "upstream_network_error"),
            UpstreamError::Unimplemented(_) => {
                (StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable")
            }
        };

        let mut api_error = Self::new(status, "upstream_error", code, message, decision_header);
        api_error.0.retry_after = error.retry_after().map(|duration| duration.as_secs());
        api_error
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let error = self.0;
        let mut body = serde_json::Map::new();
        body.insert("message".to_owned(), json!(error.message));
        body.insert("type".to_owned(), json!(error.kind));
        body.insert("code".to_owned(), json!(error.code));
        if let Some(excluded) = error.excluded {
            body.insert("excluded".to_owned(), *excluded);
        }

        let mut response = (error.status, Json(json!({"error": body}))).into_response();
        let headers = response.headers_mut();

        if let Some(retry_after) = error.retry_after {
            if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                headers.insert(RETRY_AFTER, value);
            }
        }
        if error.status == StatusCode::UNAUTHORIZED {
            headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        insert_decision(headers, &error.decision);
        response
    }
}

fn excluded_json(excluded: &[Excluded]) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut models: HashMap<String, Vec<Value>> = HashMap::new();
    let mut provider_reasons: HashMap<String, String> = HashMap::new();

    for entry in excluded {
        if !order.contains(&entry.provider) {
            order.push(entry.provider.clone());
        }
        match &entry.model {
            Some(model) => models
                .entry(entry.provider.clone())
                .or_default()
                .push(json!({"id": model, "why": entry.reason})),
            None => {
                provider_reasons
                    .entry(entry.provider.clone())
                    .or_insert_with(|| entry.reason.clone());
            }
        }
    }

    Value::Array(
        order
            .into_iter()
            .map(|provider| {
                let mut object = serde_json::Map::new();
                object.insert("provider".to_owned(), json!(provider));
                if let Some(entries) = models.remove(&provider) {
                    object.insert("models".to_owned(), Value::Array(entries));
                }
                if let Some(reason) = provider_reasons.remove(&provider) {
                    object.insert("why".to_owned(), json!(reason));
                }
                Value::Object(object)
            })
            .collect(),
    )
}

pub fn client_key_from_env() -> anyhow::Result<Secret> {
    match std::env::var("LANEMUX_KEY") {
        Ok(value) if !value.trim().is_empty() => Ok(Secret::new(value.trim())),
        _ => anyhow::bail!(
            "LANEMUX_KEY is not set, so lanemux refuses to start.\n\n\
             Set a local client key first, for example:\n\
             \x20 export LANEMUX_KEY=\"$(openssl rand -hex 32)\"\n\n\
             Clients must send: Authorization: Bearer $LANEMUX_KEY"
        ),
    }
}

pub async fn serve(config_path: PathBuf) -> anyhow::Result<()> {
    let config = Config::load(&config_path)
        .with_context(|| format!("loading config {}", config_path.display()))?;
    let key = client_key_from_env()?;
    let state = bootstrap(config, key).await?;

    let bind = state.config.server.bind.clone();
    let port = state.config.server.port;
    let addresses = tokio::net::lookup_host((bind.as_str(), port))
        .await
        .with_context(|| format!("resolving bind address {bind}:{port}"))?
        .collect::<Vec<SocketAddr>>();
    let address = addresses
        .first()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("bind address {bind}:{port} resolved to nothing"))?;

    if bind != "127.0.0.1" && bind != "::1" && bind != "localhost" {
        warn!(
            bind = %bind,
            "lanemux is binding beyond localhost; the one-bearer-key model assumes a local client"
        );
    }

    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    let local = listener.local_addr().context("reading the bound address")?;

    println!("lanemux listening on http://{local}/v1");
    for provider in &state.catalog.providers {
        match &provider.error {
            None => println!(
                "  {}: {} models ({} free)",
                provider.id, provider.model_count, provider.free_count
            ),
            Some(error) => println!("  {}: unavailable ({error})", provider.id),
        }
    }

    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;

    Ok(())
}

async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("shutdown signal received"),
        Err(error) => tracing::error!(%error, "failed to install ctrl-c handler"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_comparison_is_still_correct() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreu"));
        assert!(!constant_time_eq(b"secret", b"secret!"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn excluded_providers_are_grouped_for_the_503_body() {
        let entries = vec![
            Excluded {
                provider: "a".to_owned(),
                model: Some("m".to_owned()),
                reason: "paid".to_owned(),
            },
            Excluded {
                provider: "b".to_owned(),
                model: None,
                reason: "unreachable".to_owned(),
            },
        ];
        let value = excluded_json(&entries);
        let array = value.as_array().expect("array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["provider"], "a");
        assert_eq!(array[0]["models"][0]["id"], "m");
        assert_eq!(array[1]["why"], "unreachable");
    }
}

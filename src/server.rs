//! The front door: OpenAI-compatible routes, local bearer auth, streaming
//! passthrough, live state and the small admin surface.
//!
//! M2 adds measured state to the M1 skeleton: every outcome feeds the breaker,
//! every dispatch takes quota, every response charges the spend ledger at the
//! dispatch-time price, and eligibility reads all three.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router as AxumRouter};
use futures_util::Stream;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::catalog::{self, Catalog};
use crate::clock::{self, Clock, SystemClock};
use crate::config::Config;
use crate::mode::Class;
use crate::model::Capabilities;
use crate::pricing::{ModelsDev, PriceBook};
use crate::provider::{
    ByteStream, ChatBody, ChatRequest, HttpProvider, Provider, UnavailableProvider, UpstreamError,
    build_client,
};
use crate::router::{Decision, Excluded, RouteError, Router};
use crate::secret::Secret;
use crate::spec::{AuthStrategy, ProviderSpec};
use crate::state::{FailureKind, RuntimeState};
use crate::store::{self, EndpointRecord, RequestRecord};
use crate::sync::Scheduler;

const DECISION_HEADER: &str = "x-lanemux-decision";
const MODE_HEADER: &str = "x-lanemux-mode";
const CATALOG_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const USAGE_TAIL_BYTES: usize = 256 * 1024;
const SYNC_POLL: Duration = Duration::from_millis(500);

/// How [`bootstrap`] is parameterised. Production uses the defaults; tests
/// inject a manual clock and a temporary database so no network or real state
/// directory is touched.
pub struct BootstrapOptions {
    pub clock: Arc<dyn Clock>,
    pub store_path: Option<PathBuf>,
    pub models_dev: Option<Arc<ModelsDev>>,
    /// Fetch models.dev once at startup. Never true in tests.
    pub fetch_models_dev: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            store_path: None,
            models_dev: None,
            fetch_models_dev: false,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub providers: Arc<Vec<Arc<dyn Provider>>>,
    /// Hot-swapped by the sync loop; readers take a cheap Arc clone.
    pub catalog: Arc<RwLock<Arc<Catalog>>>,
    pub router: Arc<Router>,
    pub key: Arc<Secret>,
    pub runtime: Arc<RuntimeState>,
    pub pricing: Arc<RwLock<Arc<PriceBook>>>,
    pub sync: Arc<Mutex<Scheduler>>,
    pub client: reqwest::Client,
    /// Whether this process should refresh models.dev with the sync.
    pub refresh_models_dev: bool,
}

impl AppState {
    pub fn catalog(&self) -> Arc<Catalog> {
        self.catalog.read().expect("catalog lock").clone()
    }

    pub fn set_catalog(&self, catalog: Catalog) {
        *self.catalog.write().expect("catalog lock") = Arc::new(catalog);
    }

    pub fn price_book(&self) -> Arc<PriceBook> {
        self.pricing.read().expect("pricing lock").clone()
    }

    fn note_sync_error(&self, provider: &str, kind: FailureKind) {
        let now = self.runtime.now_ms();
        let severe = matches!(kind, FailureKind::NotFound | FailureKind::Quota);
        self.sync
            .lock()
            .expect("sync lock")
            .record_error(provider, now, severe);
    }
}

/// Load the catalog and build everything the HTTP layer needs. A dead provider
/// is recorded as unhealthy; it never prevents the gateway from starting.
pub async fn bootstrap(config: Config, key: Secret) -> anyhow::Result<AppState> {
    bootstrap_with(config, key, BootstrapOptions::default()).await
}

pub async fn bootstrap_with(
    config: Config,
    key: Secret,
    options: BootstrapOptions,
) -> anyhow::Result<AppState> {
    let client = build_client().context("building the upstream HTTP client")?;

    let mut models_dev = options.models_dev.clone();
    if options.fetch_models_dev && models_dev.is_none() {
        match crate::pricing::fetch_models_dev(&client).await {
            Ok(catalog) => {
                info!(
                    models = catalog.model_count(),
                    providers = catalog.provider_count(),
                    "loaded models.dev prices"
                );
                models_dev = Some(Arc::new(catalog));
            }
            Err(error) => {
                warn!(%error, "models.dev is unavailable; prices fall back to provider and config")
            }
        }
    }

    let price_book = Arc::new(PriceBook::new(config.pricing_overrides.clone(), models_dev));

    let providers = config
        .providers
        .iter()
        .map(|spec| build_provider(spec.clone(), client.clone()))
        .collect::<Vec<_>>();
    let catalog = catalog::discover(&providers, CATALOG_TIMEOUT, &price_book).await;
    let router = Router::new(config.modes.clone(), config.router.default_mode.clone());

    let store_path = options
        .store_path
        .clone()
        .unwrap_or_else(store::default_db_path);
    let clock = options.clock.clone();
    let runtime = RuntimeState::open(&store_path, &config, clock)
        .with_context(|| format!("opening state at {}", store_path.display()))?;
    let now = runtime.now_ms();
    runtime.persist_endpoints(endpoint_records(&catalog, now));

    let state = AppState {
        config: Arc::new(config),
        providers: Arc::new(providers),
        catalog: Arc::new(RwLock::new(Arc::new(catalog))),
        router: Arc::new(router),
        key: Arc::new(key),
        runtime: Arc::new(runtime),
        pricing: Arc::new(RwLock::new(price_book)),
        sync: Arc::new(Mutex::new(Scheduler::new(now))),
        client,
        refresh_models_dev: options.fetch_models_dev,
    };

    Ok(state)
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
    let catalog = state.catalog();

    let mut data = Vec::with_capacity(
        1 + state.config.modes.len() * Class::ALL.len() + catalog.endpoints.len(),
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

    for endpoint in &catalog.endpoints {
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
                "price_known": endpoint.price.is_some(),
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
    let catalog = state.catalog();
    let decision = state
        .router
        .choose_with(&route_request, &catalog, state.runtime.as_ref())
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

    // Reserve the worst-case spend first. This is the atomic half of budget
    // admission: two concurrent requests cannot both take the last cent.
    let reserved = match decision.mode.as_deref() {
        Some(mode_id) => {
            let mode = state
                .config
                .mode(mode_id)
                .ok_or_else(|| ApiError::internal(format!("unknown mode `{mode_id}`")))?;
            state
                .runtime
                .try_reserve_budget(mode, decision.worst_case)
                .map_err(|reason| {
                    ApiError::from_route(RouteError::NoEligible {
                        model: route_request.raw_model.clone(),
                        mode: mode_id.to_owned(),
                        excluded: vec![Excluded {
                            provider: decision.provider_id.clone(),
                            model: Some(decision.model_id.clone()),
                            reason,
                        }],
                    })
                })?
        }
        None => 0.0,
    };

    // Optimistic quota reservation before dispatch. A failed request still
    // spent a slot upstream; only the headers or a 429 can correct it.
    state.runtime.take_quota(&decision.provider_id);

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
    let estimate = route_request.estimate;
    let started = Instant::now();

    let upstream = match provider.chat(request).await {
        Ok(upstream) => upstream,
        Err(error) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let kind = FailureKind::from_upstream(&error);
            state.runtime.observe_failure(
                &decision.provider_id,
                &decision.model_id,
                kind,
                error.status_code(),
                Some(latency_ms),
                error.retry_after(),
            );
            state.note_sync_error(&decision.provider_id, kind);
            if let Some(mode) = decision.mode.as_deref() {
                state.runtime.release_budget(mode, reserved);
            }
            state.runtime.record_request(RequestRecord {
                at: state.runtime.now_ms(),
                provider: decision.provider_id.clone(),
                model: decision.model_id.clone(),
                mode: decision.mode.clone(),
                prompt_tokens: None,
                completion_tokens: None,
                cost_usd: None,
                estimated: false,
                latency_ms: Some(latency_ms),
                outcome: format!("error:{}", kind.as_str()),
            });
            return Err(ApiError::from_upstream(error, &decision));
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    state.runtime.observe_success(
        &decision.provider_id,
        &decision.model_id,
        upstream.status.as_u16(),
        Some(latency_ms),
    );
    // A success is the best available reconciliation signal; a learned 429
    // still wins because it sets `exhausted_until` independently.
    state
        .runtime
        .reconcile_quota(&decision.provider_id, &upstream.headers);

    let content_type = upstream.content_type.unwrap_or_else(|| {
        if is_stream {
            "text/event-stream".to_owned()
        } else {
            "application/json".to_owned()
        }
    });

    let body = match upstream.body {
        ChatBody::Full(bytes) => {
            let usage = usage_from_bytes(&bytes);
            charge_usage(
                &state, &decision, estimate, usage, latency_ms, is_stream, reserved,
            );
            Body::from(bytes)
        }
        ChatBody::Stream(stream) => {
            let tap = UsageTap::new(stream, {
                let state = state.clone();
                let decision = decision.clone();
                move |usage| {
                    charge_usage(
                        &state, &decision, estimate, usage, latency_ms, true, reserved,
                    );
                }
            });
            Body::from_stream(tap)
        }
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
    let catalog = state.catalog();
    let now = state.runtime.now_ms();

    let providers = catalog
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

    let breakers = state
        .runtime
        .breaker_views()
        .into_iter()
        .map(|view| {
            json!({
                "provider": view.provider,
                "model": view.model,
                "state": view.state.as_str(),
                "open_until": view.open_until.map(clock::iso_utc),
                "reason": view.reason,
                "samples": view.samples,
                "error_rate": view.error_rate,
                "last_error": view.last_error,
            })
        })
        .collect::<Vec<_>>();

    let quota = state
        .runtime
        .quota_snapshot()
        .into_iter()
        .map(|(provider, kind, window)| {
            json!({
                "provider": provider,
                "kind": kind.as_str(),
                "used": window.used,
                "limit": window.limit,
                "remaining": window.remaining(),
                "reset_at": clock::iso_utc(window.reset_at),
                "exhausted_until": window.exhausted_until.map(clock::iso_utc),
                "confidence": window.confidence,
            })
        })
        .collect::<Vec<_>>();

    let period = clock::month_period(now);
    let budgets = state
        .config
        .modes
        .iter()
        .map(|mode| {
            let spent = state.runtime.month_spent(&mode.id, &period);
            json!({
                "mode": mode.id,
                "period": period,
                "spent_usd": spent,
                "budget_usd": (mode.monthly_budget > 0.0).then_some(mode.monthly_budget),
                "remaining_usd": state.runtime.budget_remaining(mode, &period),
            })
        })
        .collect::<Vec<_>>();

    let endpoints = catalog
        .endpoints
        .iter()
        .map(|endpoint| {
            let why = state.runtime.admission_exclusion(
                &endpoint.provider_id,
                &endpoint.model.id,
                None,
                0.0,
            );
            json!({
                "provider": &endpoint.provider_id,
                "model": &endpoint.model.id,
                "up": why.is_none(),
                "why": why,
                "price_known": endpoint.price.is_some(),
                "price_source": endpoint.price.map(|price| price.source.as_str()),
            })
        })
        .collect::<Vec<_>>();

    let (interval_ms, last_sync, next_due) = {
        let scheduler = state.sync.lock().expect("sync lock");
        (
            scheduler.interval_ms(now),
            scheduler.last_sync(),
            scheduler.last_sync() + scheduler.interval_ms(now),
        )
    };

    let healthy = catalog.providers.iter().any(|provider| provider.reachable);

    Ok(respond(
        Json(json!({
            "status": if healthy { "ok" } else { "degraded" },
            "providers": providers,
            "breakers": breakers,
            "quota": quota,
            "budgets": budgets,
            "endpoints": endpoints,
            "sync": {
                "interval_ms": interval_ms,
                "last_sync": clock::iso_utc(last_sync),
                "next_due": clock::iso_utc(next_due),
            },
        }))
        .into_response(),
        "none/none why=health",
    ))
}

async fn catalog(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    authorize(&state, &headers)?;
    let catalog = state.catalog();

    let models = catalog
        .endpoints
        .iter()
        .map(|endpoint| {
            let price = endpoint.price;
            json!({
                "provider": &endpoint.provider_id,
                "id": &endpoint.model.id,
                "pinned_id": format!("{}/{}", endpoint.provider_id, endpoint.model.id),
                "free": endpoint.free,
                "context_length": endpoint.model.context_length,
                "capabilities": capabilities_json(endpoint.model.capabilities),
                "pricing": price.map(|price| json!({
                    "prompt": price.pricing.prompt,
                    "completion": price.pricing.completion,
                    "input_per_mtok": price.pricing.input_per_mtok(),
                    "output_per_mtok": price.pricing.output_per_mtok(),
                })),
                "price_source": price.map(|price| price.source.as_str()),
                "price_known": price.is_some(),
                "warning": price.is_none().then_some(
                    "no price from provider, models.dev or override; excluded from every \
                     capped mode"
                ),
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

// ---- usage, spend and the streaming tap ---------------------------------

#[derive(Debug, Clone, Copy)]
struct Usage {
    prompt_tokens: u64,
    completion_tokens: u64,
    estimated: bool,
}

fn usage_from_value(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?;
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(as_u64)?;
    let completion = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(as_u64)?;
    Some(Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        estimated: false,
    })
}

fn usage_from_bytes(bytes: &[u8]) -> Option<Usage> {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(usage) = usage_from_value(&value) {
            return Some(usage);
        }
    }
    usage_from_sse(bytes)
}

/// Find the last `usage` object in an SSE body. Streaming providers send it on
/// the final chunk, sometimes only when `stream_options.include_usage` is set.
fn usage_from_sse(bytes: &[u8]) -> Option<Usage> {
    let text = String::from_utf8_lossy(bytes);
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        let Some(data) = line
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|data| !data.is_empty() && *data != "[DONE]")
        else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            if let Some(usage) = usage_from_value(&value) {
                found = Some(usage);
            }
        }
    }
    found
}

fn as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
}

/// Charge the spend ledger at the price snapshotted at dispatch. Missing usage
/// is estimated from the same token counter admission used, and marked so
/// `lanemux spend` can say how much of the total is guesswork.
fn charge_usage(
    state: &AppState,
    decision: &Decision,
    estimate: crate::router::RequestEstimate,
    usage: Option<Usage>,
    latency_ms: u64,
    streamed: bool,
    reserved: f64,
) {
    if let Some(mode) = decision.mode.as_deref() {
        state.runtime.release_budget(mode, reserved);
    }
    let usage = usage.unwrap_or(Usage {
        prompt_tokens: estimate.input_tokens,
        completion_tokens: estimate.max_tokens,
        estimated: true,
    });

    let mut cost = 0.0;
    if let Some(price) = decision.price {
        cost = usage.prompt_tokens as f64 * price.pricing.prompt
            + usage.completion_tokens as f64 * price.pricing.completion;
        let estimated_usd = if usage.estimated { cost } else { 0.0 };
        let mode = decision.mode.as_deref().unwrap_or("pin");
        state
            .runtime
            .charge_spend(mode, &decision.provider_id, cost, estimated_usd);
    }

    state.runtime.record_request(RequestRecord {
        at: state.runtime.now_ms(),
        provider: decision.provider_id.clone(),
        model: decision.model_id.clone(),
        mode: decision.mode.clone(),
        prompt_tokens: Some(usage.prompt_tokens),
        completion_tokens: Some(usage.completion_tokens),
        cost_usd: decision.price.map(|_| cost),
        estimated: usage.estimated,
        latency_ms: Some(latency_ms),
        outcome: if streamed {
            "ok:stream".to_owned()
        } else {
            "ok".to_owned()
        },
    });
}

/// Wraps an upstream byte stream, keeps a bounded tail for usage extraction,
/// and charges the ledger exactly once when the stream ends or is dropped.
struct UsageTap {
    inner: ByteStream,
    tail: Vec<u8>,
    on_done: Option<Box<dyn FnOnce(Option<Usage>) + Send>>,
    finished: AtomicBool,
}

impl UsageTap {
    fn new(inner: ByteStream, on_done: impl FnOnce(Option<Usage>) + Send + 'static) -> Self {
        Self {
            inner,
            tail: Vec::new(),
            on_done: Some(Box::new(on_done)),
            finished: AtomicBool::new(false),
        }
    }

    fn finish(&mut self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        let usage = usage_from_sse(&self.tail);
        if let Some(callback) = self.on_done.take() {
            callback(usage);
        }
    }
}

impl Stream for UsageTap {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.tail.extend_from_slice(&chunk);
                if this.tail.len() > USAGE_TAIL_BYTES {
                    let excess = this.tail.len() - USAGE_TAIL_BYTES;
                    this.tail.drain(..excess);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.finish();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for UsageTap {
    fn drop(&mut self) {
        self.finish();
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

fn endpoint_records(catalog: &Catalog, now: i64) -> Vec<EndpointRecord> {
    catalog
        .endpoints
        .iter()
        .map(|endpoint| EndpointRecord {
            provider: endpoint.provider_id.clone(),
            model: endpoint.model.id.clone(),
            base_url: catalog
                .provider(&endpoint.provider_id)
                .map(|provider| provider.base_url.clone())
                .unwrap_or_default(),
            context_length: endpoint.model.context_length,
            price_in: endpoint.price.map(|price| price.pricing.prompt),
            price_out: endpoint.price.map(|price| price.pricing.completion),
            price_source: endpoint.price.map(|price| price.source.as_str().to_owned()),
            free: endpoint.free,
            updated_at: now,
        })
        .collect()
}

// ---- catalog sync -------------------------------------------------------

/// Run the adaptive sync loop. Tokio drives the wall clock, but the decision
/// of *when* to sync lives in [`Scheduler`], which is clock-injected and
/// unit-tested without sleeping.
fn spawn_sync(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SYNC_POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;

            let now = state.runtime.now_ms();
            let (forced, due) = {
                let mut scheduler = state.sync.lock().expect("sync lock");
                (scheduler.take_forced_refresh(), scheduler.due(now))
            };
            if forced.is_none() && !due {
                continue;
            }

            if forced.is_none() && state.refresh_models_dev {
                match crate::pricing::fetch_models_dev(&state.client).await {
                    Ok(models_dev) => {
                        let next = (*state.price_book())
                            .clone()
                            .with_models_dev(Arc::new(models_dev));
                        *state.pricing.write().expect("pricing lock") = Arc::new(next);
                    }
                    Err(error) => {
                        warn!(%error, "models.dev refresh failed; keeping the previous prices");
                    }
                }
            }

            let prices = state.price_book();
            let current = state.catalog();
            let refreshed = catalog::sync(
                &state.providers,
                &current,
                &prices,
                forced.as_deref(),
                CATALOG_TIMEOUT,
            )
            .await;

            let old = current
                .endpoints
                .iter()
                .map(|endpoint| (endpoint.provider_id.clone(), endpoint.model.id.clone()))
                .collect::<std::collections::HashSet<_>>();
            let new = refreshed
                .endpoints
                .iter()
                .map(|endpoint| (endpoint.provider_id.clone(), endpoint.model.id.clone()))
                .collect::<std::collections::HashSet<_>>();
            let added = new.difference(&old).count();
            let removed = old.difference(&new).count();

            state.set_catalog(refreshed);
            let catalog = state.catalog();
            state
                .runtime
                .persist_endpoints(endpoint_records(&catalog, state.runtime.now_ms()));
            state.runtime.prune();

            let finished = state.runtime.now_ms();
            state.sync.lock().expect("sync lock").record_sync(finished);

            info!(
                added,
                removed,
                forced = forced.as_deref().unwrap_or("none"),
                "catalog synced"
            );
        }
    });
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
    // Tests and air-gapped hosts can turn the models.dev fetch off; it is the
    // only network call startup makes beyond the providers themselves.
    let options = BootstrapOptions {
        fetch_models_dev: !matches!(
            std::env::var("LANEMUX_MODELS_DEV").as_deref(),
            Ok("off") | Ok("0") | Ok("false")
        ),
        ..BootstrapOptions::default()
    };
    let state = bootstrap_with(config, key, options).await?;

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
    for provider in &state.catalog().providers {
        match &provider.error {
            None => println!(
                "  {}: {} models ({} free)",
                provider.id, provider.model_count, provider.free_count
            ),
            Some(error) => println!("  {}: unavailable ({error})", provider.id),
        }
    }

    spawn_sync(state.clone());

    axum::serve(listener, build_router(state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;

    state.runtime.flush();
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

    #[test]
    fn usage_is_read_from_openai_and_anthropic_shapes() {
        let openai = usage_from_bytes(br#"{"usage":{"prompt_tokens":12,"completion_tokens":3}}"#)
            .expect("openai usage");
        assert_eq!(openai.prompt_tokens, 12);
        assert_eq!(openai.completion_tokens, 3);
        assert!(!openai.estimated);

        let anthropic = usage_from_bytes(br#"{"usage":{"input_tokens":9,"output_tokens":2}}"#)
            .expect("anthropic usage");
        assert_eq!(anthropic.prompt_tokens, 9);
        assert_eq!(anthropic.completion_tokens, 2);
    }

    #[test]
    fn usage_is_read_from_the_last_sse_chunk() {
        let body = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n\
data: [DONE]\n\n";
        let usage = usage_from_sse(body).expect("usage");
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 2);
    }
}

mod common;

// M2 end-to-end state tests. Everything is local: fake upstreams, a manual
// clock, and a temporary SQLite file. No external network.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::sync::Notify;

use lanemux::clock::{Clock, ManualClock, SystemClock};
use lanemux::model::Pricing;
use lanemux::pricing::{ModelsDev, PriceSource, ResolvedPrice};
use lanemux::server::{AdmissionMode, BootstrapOptions};
use lanemux::state::RuntimeState;

use common::{KEY, model, models_router, spawn, start_proxy_with, unique_store_path};

const NOW: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z

fn options(tag: &str, clock: Option<Arc<ManualClock>>) -> BootstrapOptions {
    BootstrapOptions {
        clock: clock
            .map(|clock| clock as Arc<dyn Clock>)
            .unwrap_or_else(|| Arc::new(SystemClock)),
        store_path: Some(unique_store_path(tag)),
        models_dev: None,
        fetch_models_dev: false,
        admission: AdmissionMode::Off,
        notifier: None,
    }
}

fn free_config(upstream: &str, mode: &str) -> String {
    format!(
        r#"
[router]
default_mode = "{mode}"

[modes.capped]
label = "Capped"
max_price = {{ input = 10.0, output = 10.0 }}
max_request_cost = 1.0
monthly_budget = 0.0
min_quality = 0.0
objective = "cost"
on_budget_end = "fail"

[providers.acme]
base_url = "{upstream}"
auth = {{ type = "none" }}
free = {{ kind = "pricing_zero" }}
limits = {{ rpm = 20, rpd = 50 }}
"#
    )
}

fn cheap_model(id: &str) -> Value {
    json!({
        "id": id,
        "context_length": 131_072,
        "pricing": {"prompt": "0.0000005", "completion": "0.000001"},
        "supported_parameters": ["tools", "response_format"]
    })
}

fn unpriced_model(id: &str) -> Value {
    json!({
        "id": id,
        "context_length": 131_072,
        "supported_parameters": ["tools", "response_format"]
    })
}

const OK_BODY: &[u8] = br#"{"id":"chatcmpl-m2","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#;

async fn ok_chat() -> Response {
    common::json_response(Bytes::from_static(OK_BODY))
}

#[derive(Default)]
struct Calls(AtomicUsize);

async fn first_429_then_ok(State(calls): State<Arc<Calls>>) -> Response {
    let call = calls.0.fetch_add(1, Ordering::SeqCst);
    if call == 0 {
        Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("retry-after", "42")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"error":{"message":"slow down"}}"#))
            .expect("429 response")
    } else {
        ok_chat().await
    }
}

async fn first_402_then_ok(State(calls): State<Arc<Calls>>) -> Response {
    let call = calls.0.fetch_add(1, Ordering::SeqCst);
    if call == 0 {
        Response::builder()
            .status(StatusCode::PAYMENT_REQUIRED)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"error":{"message":"out of credit"}}"#))
            .expect("402 response")
    } else {
        ok_chat().await
    }
}

fn chat_request(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 32,
        "stream": false
    })
}

async fn health(base: &str) -> Value {
    let root = base.trim_end_matches("/v1");
    reqwest::Client::new()
        .get(format!("{root}/_system/health"))
        .bearer_auth(KEY)
        .send()
        .await
        .expect("health response")
        .json()
        .await
        .expect("health json")
}

/// 2. A `429` with `Retry-After: 42` removes the endpoint for 42 seconds and
/// eligibility explains why. The breaker half-opens afterwards.
#[tokio::test]
async fn rate_limit_retry_after_removes_the_endpoint_for_42_seconds() {
    let clock = Arc::new(ManualClock::new(NOW));
    let calls = Arc::new(Calls::default());
    let models = vec![model("free-model", 131_072, true, true)];
    let upstream: Router<Arc<Calls>> = Router::new()
        .route(
            "/v1/models",
            get(move || {
                let models = models.clone();
                async move { Json(json!({"data": models})) }
            }),
        )
        .route("/v1/chat/completions", post(first_429_then_ok));
    let (upstream_base, _upstream) = spawn(upstream.with_state(calls.clone())).await;
    let (proxy, _proxy, _state) = start_proxy_with(
        &free_config(&format!("{upstream_base}/v1"), "free"),
        options("rate-limit", Some(clock.clone())),
    )
    .await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("first request");
    assert_eq!(first.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        first
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("42")
    );

    let second = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("second request");
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = second.json().await.expect("error json");
    let excluded = body["error"]["excluded"].to_string();
    assert!(
        excluded.contains("breaker open") || excluded.contains("quota exhausted"),
        "the exclusion reason must name the breaker or the learned quota: {excluded}"
    );
    assert_eq!(calls.0.load(Ordering::SeqCst), 1, "must not retry");

    let health = health(&proxy).await;
    let breaker = health["breakers"]
        .as_array()
        .expect("breakers")
        .iter()
        .find(|entry| entry["model"] == "free-model")
        .expect("breaker row");
    assert_eq!(breaker["state"], "open");
    let quota_exhausted = health["quota"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["provider"] == "acme" && row["kind"] == "rpm" && row["exhausted_until"].is_string()
        })
    });
    assert!(quota_exhausted, "the learned 429 must be visible: {health}");

    clock.advance_secs(43);

    let third = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("third request");
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!(calls.0.load(Ordering::SeqCst), 2);
}

/// 3. A `402` opens a 15-minute breaker and the request is never retried.
#[tokio::test]
async fn payment_required_opens_a_fifteen_minute_breaker() {
    let clock = Arc::new(ManualClock::new(NOW));
    let calls = Arc::new(Calls::default());
    let models = vec![model("free-model", 131_072, true, true)];
    let upstream: Router<Arc<Calls>> = Router::new()
        .route(
            "/v1/models",
            get(move || {
                let models = models.clone();
                async move { Json(json!({"data": models})) }
            }),
        )
        .route("/v1/chat/completions", post(first_402_then_ok));
    let (upstream_base, _upstream) = spawn(upstream.with_state(calls.clone())).await;
    let (proxy, _proxy, _state) = start_proxy_with(
        &free_config(&format!("{upstream_base}/v1"), "free"),
        options("payment", Some(clock.clone())),
    )
    .await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("first request");
    assert_eq!(first.status(), StatusCode::BAD_GATEWAY);

    let second = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("second request");
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls.0.load(Ordering::SeqCst), 1, "402 must not be retried");

    let health = health(&proxy).await;
    let breaker = health["breakers"]
        .as_array()
        .expect("breakers")
        .iter()
        .find(|entry| entry["model"] == "free-model")
        .expect("breaker row");
    assert_eq!(breaker["state"], "open");
    let reason = breaker["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("900") || reason.contains("quota"),
        "{reason}"
    );

    // Still out after 14 minutes.
    clock.advance_secs(14 * 60);
    let third = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("third request");
    assert_eq!(third.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);

    // Half-open after 15 minutes, and the trial succeeds.
    clock.advance_secs(61);
    let fourth = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("fourth request");
    assert_eq!(fourth.status(), StatusCode::OK);
    assert_eq!(calls.0.load(Ordering::SeqCst), 2);
}

/// 5. An exhausted mode budget excludes the endpoint and the 503 says so.
#[tokio::test]
async fn exhausted_mode_budget_is_excluded_and_named() {
    let upstream = models_router(vec![cheap_model("priced-model")])
        .route("/v1/chat/completions", post(ok_chat));
    let (upstream_base, _upstream) = spawn(upstream).await;
    let config = free_config(&format!("{upstream_base}/v1"), "capped")
        .replace("monthly_budget = 0.0", "monthly_budget = 0.001");
    let (proxy, _proxy, state) = start_proxy_with(&config, options("budget", None)).await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("capped"))
        .send()
        .await
        .expect("first request");
    assert_eq!(first.status(), StatusCode::OK);

    state.runtime.charge_spend("capped", "acme", 0.0015, 0.0);

    let second = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("capped"))
        .send()
        .await
        .expect("second request");
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = second.json().await.expect("error json");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.contains("budget exhausted"), "{message}");
    assert!(
        body["error"]["excluded"].to_string().contains("budget"),
        "{}",
        body["error"]["excluded"]
    );
}

/// 7. A model priced only by models.dev routes normally, and the catalog
/// reports where the price came from.
#[tokio::test]
async fn models_dev_priced_model_routes_and_reports_its_source() {
    let upstream = models_router(vec![unpriced_model("dev-priced")])
        .route("/v1/chat/completions", post(ok_chat));
    let (upstream_base, _upstream) = spawn(upstream).await;

    let mut options = options("models-dev", None);
    options.models_dev = Some(Arc::new(
        ModelsDev::parse(include_str!("fixtures/models_dev.json")).expect("fixture"),
    ));

    let (proxy, _proxy, state) =
        start_proxy_with(&free_config(&format!("{upstream_base}/v1"), "low"), options).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("low"))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("x-lanemux-decision")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|decision| decision.starts_with("acme/dev-priced ")),
        "unexpected decision header"
    );

    let root = proxy.trim_end_matches("/v1");
    let catalog: Value = reqwest::Client::new()
        .get(format!("{root}/_system/catalog"))
        .bearer_auth(KEY)
        .send()
        .await
        .expect("catalog response")
        .json()
        .await
        .expect("catalog json");
    let entry = catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["id"] == "dev-priced")
        .expect("catalog entry");
    assert_eq!(entry["price_source"], "models.dev");
    assert_eq!(entry["price_known"], true);

    let _ = state;
}

/// 8. Spend is charged at the dispatch-time price even when the catalog price
/// changes while the request is in flight.
#[tokio::test]
async fn spend_uses_the_dispatch_time_price() {
    #[derive(Default)]
    struct Gate {
        entered: Notify,
        release: Notify,
    }

    async fn gated_chat(State(gate): State<Arc<Gate>>) -> Response {
        gate.entered.notify_one();
        gate.release.notified().await;
        common::json_response(Bytes::from_static(OK_BODY))
    }

    let gate = Arc::new(Gate::default());
    let upstream: Router<Arc<Gate>> = Router::new()
        .route(
            "/v1/models",
            get(move || async move { Json(json!({"data": [cheap_model("priced-model")]})) }),
        )
        .route("/v1/chat/completions", post(gated_chat));
    let (upstream_base, _upstream) = spawn(upstream.with_state(gate.clone())).await;

    let config = free_config(&format!("{upstream_base}/v1"), "capped")
        .replace("monthly_budget = 0.0", "monthly_budget = 1000.0");
    let (proxy, _proxy, state) = start_proxy_with(&config, options("dispatch-price", None)).await;

    let proxy_task = tokio::spawn({
        let proxy = proxy.clone();
        async move {
            reqwest::Client::new()
                .post(format!("{proxy}/chat/completions"))
                .bearer_auth(KEY)
                .json(&chat_request("capped"))
                .send()
                .await
                .expect("request")
                .status()
        }
    });

    gate.entered.notified().await;

    // Reprice while the upstream request is still in flight. The old price is
    // 0.0000005 in / 0.000001 out; the new price is ten times higher.
    let mut catalog = (*state.catalog()).clone();
    for endpoint in &mut catalog.endpoints {
        endpoint.price = Some(ResolvedPrice {
            pricing: Pricing {
                prompt: 0.000005,
                completion: 0.00001,
            },
            source: PriceSource::Provider,
        });
    }
    state.set_catalog(catalog);

    gate.release.notify_one();
    let status = proxy_task.await.expect("proxy task");
    assert_eq!(status, StatusCode::OK);

    let rows = state.runtime.spend_snapshot();
    let row = rows
        .iter()
        .find(|(mode, provider, _, _)| mode == "capped" && provider == "acme")
        .expect("spend row");
    // usage: 10 prompt + 2 completion at the dispatch-time price.
    let expected = 10.0 * 0.0000005 + 2.0 * 0.000001;
    assert!(
        (row.3.usd - expected).abs() < 1e-12,
        "expected {expected}, got {} (a repricing rewrote history)",
        row.3.usd
    );
}

/// `lanemux spend` reports the month per mode and provider and says how much
/// of it is estimated.
#[test]
fn spend_cli_reports_estimated_spend() {
    use std::process::Command;

    let path = unique_store_path("cli-spend");
    let config = lanemux::config::Config::parse(
        r#"
[router]
default_mode = "low"

[providers.acme]
base_url = "http://127.0.0.1:9/v1"
auth = { type = "none" }
free = { kind = "all" }
"#,
    )
    .expect("config");
    let clock = Arc::new(ManualClock::new(NOW)) as Arc<dyn Clock>;
    {
        let state = RuntimeState::open(&path, &config, clock.clone()).expect("state");
        state.charge_spend("low", "acme", 0.5, 0.125);
        state.charge_spend("free", "acme", 0.0, 0.0);
        state.flush();
    }

    let period = lanemux::clock::month_period(NOW);
    let output = Command::new(env!("CARGO_BIN_EXE_lanemux"))
        .args([
            "spend",
            "--db",
            path.to_str().expect("path"),
            "--month",
            &period,
            "--json",
        ])
        .output()
        .expect("run lanemux spend");
    assert!(
        output.status.success(),
        "spend failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: Value = serde_json::from_slice(&output.stdout).expect("spend json");
    assert_eq!(report["period"], period);
    let low = report["by_mode"]
        .as_array()
        .expect("by_mode")
        .iter()
        .find(|row| row["mode"] == "low")
        .expect("low row");
    assert!((low["usd"].as_f64().expect("usd") - 0.5).abs() < 1e-9);
    assert!((low["estimated_usd"].as_f64().expect("estimated") - 0.125).abs() < 1e-9);
    assert!(
        report["by_provider"]
            .as_array()
            .expect("by_provider")
            .iter()
            .any(|row| row["provider"] == "acme" && row["usd"].as_f64() == Some(0.5))
    );
}

#[tokio::test]
async fn health_reports_quota_and_endpoint_state() {
    let upstream = models_router(vec![model("free-model", 131_072, true, true)])
        .route("/v1/chat/completions", post(ok_chat));
    let (upstream_base, _upstream) = spawn(upstream).await;
    let (proxy, _proxy, _state) = start_proxy_with(
        &free_config(&format!("{upstream_base}/v1"), "free"),
        options("health", None),
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&chat_request("free"))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);

    let health = health(&proxy).await;
    assert_eq!(health["status"], "ok");
    assert!(health["quota"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["kind"] == "rpm" && row["used"] == 1)
    }));
    assert!(
        health["endpoints"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["up"] == true))
    );
    assert_eq!(health["sync"]["interval_ms"], 300_000);

    let cost = response
        .headers()
        .get("x-lanemux-decision")
        .map(HeaderValue::to_str)
        .transpose()
        .expect("decision header")
        .unwrap_or_default()
        .to_owned();
    assert!(cost.starts_with("acme/free-model "), "{cost}");
}

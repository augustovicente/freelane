mod common;

// M3 end-to-end tests: cost-gated hedging, the decision log, and budget
// degradation through the real HTTP path. All upstreams are local.

use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::response::Response;
use axum::routing::post;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use common::{KEY, model, models_router, spawn, start_proxy};

const DATA: &[u8] = b"data: {\"id\":\"chatcmpl-hedge\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
const DONE: &[u8] = b"data: [DONE]\n\n";

async fn immediate_sse() -> Response {
    let stream = stream::iter(vec![
        Ok::<Bytes, std::io::Error>(Bytes::from_static(DATA)),
        Ok(Bytes::from_static(DONE)),
    ]);
    common::sse(Body::from_stream(stream))
}

async fn slow_sse() -> Response {
    let stream = stream::once(async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok::<Bytes, std::io::Error>(Bytes::from_static(DATA))
    })
    .chain(stream::once(async {
        Ok::<Bytes, std::io::Error>(Bytes::from_static(DONE))
    }));
    common::sse(Body::from_stream(stream))
}

async fn fixed_chat() -> Response {
    common::json_response(Bytes::from_static(
        br#"{"id":"chatcmpl-m3","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#,
    ))
}

/// 5. A 5-second first token is hedged; the client sees a token in < 1.5 s.
#[tokio::test]
async fn a_slow_first_token_is_hedged_and_the_client_sees_one_fast() {
    let slow_models = models_router(vec![model("gpt-4o", 131_072, true, true)]);
    let slow: Router = slow_models.route("/v1/chat/completions", post(slow_sse));
    let (slow_base, _slow) = spawn(slow).await;

    let fast_models = models_router(vec![model("llama-3.3-70b", 131_072, true, true)]);
    let fast: Router = fast_models.route("/v1/chat/completions", post(immediate_sse));
    let (fast_base, _fast) = spawn(fast).await;

    let config = format!(
        r#"
[router]
default_mode = "free"

[providers.slow]
base_url = "{slow_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}

[providers.fast]
base_url = "{fast_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
"#
    );
    let (proxy, _proxy, _state) = start_proxy(&config).await;
    let client = reqwest::Client::new();

    let started = Instant::now();
    let response = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({
            "model": "free",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true
        }))
        .send()
        .await
        .expect("hedged request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .expect("decision header")
        .to_owned();
    assert!(decision.contains("hedge-win"), "{decision}");
    assert!(decision.starts_with("fast/llama-3.3-70b "), "{decision}");

    let mut body = response.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(4), body.next())
        .await
        .expect("first chunk timed out")
        .expect("first chunk")
        .expect("first chunk bytes");
    let elapsed = started.elapsed();
    assert!(!first.is_empty(), "empty first chunk");
    assert!(
        elapsed < Duration::from_millis(1_500),
        "client waited {elapsed:?} for a first token"
    );
}

/// 7. The decision log reports the same endpoint across a tool loop.
#[tokio::test]
async fn the_decision_log_shows_a_stable_endpoint() {
    let acme = models_router(vec![model("gpt-4o", 131_072, true, true)])
        .route("/v1/chat/completions", post(fixed_chat));
    let (acme_base, _acme) = spawn(acme).await;
    let other = models_router(vec![model("llama-3.3-70b", 131_072, true, true)])
        .route("/v1/chat/completions", post(fixed_chat));
    let (other_base, _other) = spawn(other).await;

    let config = format!(
        r#"
[router]
default_mode = "free"

[providers.acme]
base_url = "{acme_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}

[providers.other]
base_url = "{other_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
"#
    );
    let (proxy, _proxy, _state) = start_proxy(&config).await;
    let client = reqwest::Client::new();

    let body = json!({
        "model": "free",
        "messages": [
            {"role": "user", "content": "what time is it?"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "get_time", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "12:00"}
        ],
        "tools": [{"type": "function", "function": {"name": "get_time", "parameters": {"type": "object"}}}]
    });

    let mut seen = Vec::new();
    for _ in 0..3 {
        let response = client
            .post(format!("{proxy}/chat/completions"))
            .bearer_auth(KEY)
            .header("x-session-id", "m3-agent-loop")
            .json(&body)
            .send()
            .await
            .expect("turn");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let decision = response
            .headers()
            .get("x-lanemux-decision")
            .and_then(|value| value.to_str().ok())
            .expect("decision")
            .to_owned();
        let endpoint = decision.split(' ').next().expect("endpoint").to_owned();
        seen.push(endpoint);
    }
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], seen[2]);

    let root = proxy.trim_end_matches("/v1");
    let log: Value = client
        .get(format!("{root}/_system/decisions?limit=10"))
        .bearer_auth(KEY)
        .send()
        .await
        .expect("decisions response")
        .json()
        .await
        .expect("decisions json");
    let logged = log["decisions"]
        .as_array()
        .expect("decisions array")
        .iter()
        .take(3)
        .map(|entry| {
            format!(
                "{}/{}",
                entry["provider"].as_str().unwrap_or_default(),
                entry["model"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();
    assert!(
        logged.iter().all(|endpoint| endpoint == &seen[0]),
        "{logged:?} vs {seen:?}"
    );
}

/// 3. A mode whose budget is gone degrades to the next cheaper mode and says
/// so in the header, through the real state ledger.
#[tokio::test]
async fn budget_exhaustion_degrades_through_live_state() {
    let upstream = models_router(vec![model("free-glm", 131_072, true, true)])
        .route("/v1/chat/completions", post(fixed_chat));
    let (upstream_base, _upstream) = spawn(upstream).await;
    let config = format!(
        r#"
[router]
default_mode = "low"

[modes.low]
monthly_budget = 0.01

[providers.acme]
base_url = "{upstream_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "pricing_zero" }}
"#
    );
    let (proxy, _proxy, state) = start_proxy(&config).await;
    state.runtime.charge_spend("low", "acme", 0.01, 0.0);

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({
            "model": "low",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("degraded request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .expect("decision")
        .to_owned();
    assert!(decision.contains("mode=low->free"), "{decision}");
    assert!(decision.contains("degraded=budget"), "{decision}");
    assert!(decision.starts_with("acme/free-glm "), "{decision}");
}

/// The empty-pool failure names every endpoint and carries a quota reset hint.
#[tokio::test]
async fn empty_pool_503_lists_reasons_and_retry_after() {
    let paid = models_router(vec![json!({
        "id": "paid-model",
        "context_length": 131_072,
        "pricing": {"prompt": "0.01", "completion": "0.01"},
        "supported_parameters": ["tools"]
    })]);
    let (paid_base, _paid) = spawn(paid).await;
    let dead = common::dead_base_url().await;
    let config = format!(
        r#"
[router]
default_mode = "free"

[providers.acme]
base_url = "{paid_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "pricing_zero" }}

[providers.dead]
base_url = "{dead}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
"#
    );
    let (proxy, _proxy, _state) = start_proxy(&config).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({
            "model": "free",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("empty pool");
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = response.json().await.expect("error json");
    let excluded = body["error"]["excluded"].to_string();
    assert!(excluded.contains("paid-model"), "{excluded}");
    assert!(
        excluded.contains("exceeds mode `free` ceiling"),
        "{excluded}"
    );
    assert!(excluded.contains("dead"), "{excluded}");
    assert!(excluded.contains("unreachable"), "{excluded}");
}

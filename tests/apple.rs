//! Apple on-device floor: a fake OpenAI bridge, no real FoundationModels.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use lanemux::server::{AdmissionMode, BootstrapOptions};

#[derive(Clone, Default)]
struct AppleBridge {
    chat_calls: Arc<AtomicUsize>,
}

async fn apple_models(State(bridge): State<AppleBridge>) -> Json<Value> {
    let _ = bridge;
    Json(json!({
        "data": [{
            "id": "apple-intelligence",
            "context_length": 3800,
            "max_output_tokens": 1024,
            "pricing": {"prompt": "0", "completion": "0"},
            "supported_parameters": []
        }]
    }))
}

async fn apple_chat(State(bridge): State<AppleBridge>) -> Response {
    bridge.chat_calls.fetch_add(1, Ordering::SeqCst);
    let body = json!({
        "id": "chatcmpl-apple-test",
        "object": "chat.completion",
        "created": 0,
        "model": "apple-intelligence",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "on-device ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.to_string().into())
        .expect("apple response")
}

async fn spawn_apple() -> (String, AppleBridge) {
    let bridge = AppleBridge::default();
    let app = Router::new()
        .route("/v1/models", get(apple_models))
        .route("/v1/chat/completions", post(apple_chat))
        .with_state(bridge.clone());
    let (base, _) = common::spawn(app).await;
    (format!("{base}/v1"), bridge)
}

fn options(tag: &str) -> BootstrapOptions {
    BootstrapOptions {
        admission: AdmissionMode::Off,
        ..common::test_options(tag)
    }
}

fn config(remote: &str, apple: Option<&str>) -> String {
    let mut text = format!(
        r#"
[router]
default_mode = "free"

[providers.remote]
base_url = "{remote}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
limits = {{ monthly = 0 }}
"#
    );
    if let Some(apple) = apple {
        text.push_str(&format!(
            r#"
[providers.apple]
base_url = "{apple}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
pricing = {{ source = "all_free" }}
"#
        ));
    }
    text
}

fn text_body() -> Value {
    json!({
        "model": "free",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 64
    })
}

#[tokio::test]
async fn a_text_request_degrades_to_the_apple_bridge() {
    let remote = common::dead_base_url().await;
    let (apple, bridge) = spawn_apple().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&remote, Some(&apple)), options("apple-text")).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&text_body())
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);
    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(decision.contains("apple/apple-intelligence"), "{decision}");
    assert!(decision.contains("on-device"), "{decision}");
    let body: Value = response.json().await.expect("body");
    assert_eq!(
        body.pointer("/choices/0/message/content")
            .and_then(Value::as_str),
        Some("on-device ok")
    );
    assert_eq!(bridge.chat_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tools_and_over_context_requests_never_reach_the_apple_bridge() {
    let remote = common::dead_base_url().await;
    let (apple, bridge) = spawn_apple().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&remote, Some(&apple)), options("apple-guards")).await;
    let client = reqwest::Client::new();

    let mut tools = text_body();
    tools["tools"] = json!([{
        "type": "function",
        "function": {"name": "get_time", "parameters": {"type": "object", "properties": {}}}
    }]);
    let response = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&tools)
        .send()
        .await
        .expect("tools request");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let mut long = text_body();
    long["messages"] = json!([{"role": "user", "content": "x".repeat(15_000)}]);
    let response = client
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&long)
        .send()
        .await
        .expect("long request");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    assert_eq!(bridge.chat_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_over_cap_request_compresses_onto_the_apple_bridge() {
    let remote = common::dead_base_url().await;
    let (apple, bridge) = spawn_apple().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&remote, Some(&apple)), options("apple-compress")).await;

    let verbose = [
        "Please could you make sure that the file is moved to the folder.",
        "I would like you to check that the tests are not failing.",
        "Do not delete the file, only move it to /tmp/x.",
        "The user wants the report to be ready before the end of the day.",
    ]
    .join(" ")
    .repeat(65);
    let body = json!({
        "model": "free",
        "messages": [{"role": "user", "content": verbose}],
        "max_tokens": 64
    });

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&body)
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);
    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(decision.contains("apple/apple-intelligence"), "{decision}");
    assert!(decision.contains("on-device,compressed"), "{decision}");
    assert!(decision.contains("compression=caveman"), "{decision}");
    assert_eq!(bridge.chat_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unavailable_apple_provider_falls_through_to_503() {
    let remote = common::dead_base_url().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&remote, None), options("apple-unavailable")).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&text_body())
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response.text().await.expect("body");
    assert!(body.contains("no_eligible_model"), "{body}");
}

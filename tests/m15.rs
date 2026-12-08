//! M15: compression can be chosen per request from the header or the model id.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use lanemux::server::{AdmissionMode, BootstrapOptions};

const FIXED_RESPONSE: &str = r#"{"id":"chatcmpl-m15","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}}"#;

#[derive(Clone, Default)]
struct Capture {
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn capture_chat(State(capture): State<Capture>, Json(body): Json<Value>) -> Json<Value> {
    capture.bodies.lock().expect("capture lock").push(body);
    Json(serde_json::from_str(FIXED_RESPONSE).expect("fixed response"))
}

async fn spawn_capture() -> (String, Capture) {
    let capture = Capture::default();
    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [common::model("capture-model", 131_072, true, true)]
                }))
            }),
        )
        .route("/v1/chat/completions", post(capture_chat))
        .with_state(capture.clone());
    let (base, _handle) = common::spawn(upstream).await;
    (format!("{base}/v1"), capture)
}

fn config(upstream: &str, compression: &str) -> String {
    format!(
        r#"
[router]
default_mode = "free"

[compression]
{compression}

[providers.acme]
base_url = "{upstream}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
"#
    )
}

fn verbose_prompt() -> String {
    [
        "Please could you make sure that the file is moved to the folder.",
        "I would like you to check that the tests are not failing.",
        "Do not delete the file, only move it to /tmp/x.",
        "The user wants the report to be ready before the end of the day.",
    ]
    .join(" ")
    .repeat(3)
}

fn options(tag: &str) -> BootstrapOptions {
    BootstrapOptions {
        admission: AdmissionMode::Off,
        ..common::test_options(tag)
    }
}

async fn send_chat(
    proxy: &str,
    model: &str,
    prompt: &str,
    headers: HeaderMap,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .headers(headers)
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request")
}

fn compression_header(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-lanemux-compression"),
        HeaderValue::from_str(value).expect("header value"),
    );
    headers
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

fn sent(capture: &Capture) -> Vec<Value> {
    capture.bodies.lock().expect("capture lock").clone()
}

/// 1 + 5. No header inherits the global policy, and the decision says so.
#[tokio::test]
async fn no_header_inherits_the_global_setting_and_says_source_global() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-global"),
    )
    .await;

    let prompt = verbose_prompt();
    let response = send_chat(&proxy, "free", &prompt, HeaderMap::new()).await;
    assert_eq!(response.status(), StatusCode::OK);

    let decision = header(&response, "x-lanemux-decision");
    assert!(
        decision.contains("compression=caveman source=global"),
        "{decision}"
    );
    assert!(decision.contains("before="), "{decision}");
    assert!(decision.contains("after="), "{decision}");

    let compression = header(&response, "x-lanemux-compression");
    assert!(compression.starts_with("caveman "), "{compression}");

    let bodies = sent(&capture);
    assert_eq!(bodies.len(), 1);
    let body = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("compressed content");
    assert!(body.len() < prompt.len(), "{body}");
    assert!(body.contains("not"), "{body}");
    assert!(body.contains("/tmp/x"), "{body}");
}

/// 2. `off` beats the global setting and reports the header as the source.
#[tokio::test]
async fn off_header_sends_the_raw_prompt_and_says_source_header() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-off"),
    )
    .await;

    let prompt = verbose_prompt();
    let response = send_chat(&proxy, "free", &prompt, compression_header("off")).await;
    assert_eq!(response.status(), StatusCode::OK);

    let decision = header(&response, "x-lanemux-decision");
    assert!(
        decision.contains("compression=off source=header"),
        "{decision}"
    );
    let before = decision
        .split("before=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .expect("before");
    let after = decision
        .split("after=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .expect("after");
    assert_eq!(before, after, "{decision}");
    assert!(decision.contains("saved=0%"), "{decision}");
    assert_eq!(header(&response, "x-lanemux-compression"), "off");

    let bodies = sent(&capture);
    assert_eq!(bodies[0]["messages"][0]["content"], json!(prompt));
}

/// 3. An explicit policy overrides the global mode for one request.
#[tokio::test]
async fn an_explicit_caveman_header_overrides_a_global_terse_default() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"terse\""),
        options("m15-explicit"),
    )
    .await;

    let prompt = verbose_prompt();
    let response = send_chat(&proxy, "free", &prompt, compression_header("caveman")).await;
    assert_eq!(response.status(), StatusCode::OK);

    let decision = header(&response, "x-lanemux-decision");
    assert!(
        decision.contains("compression=caveman source=header"),
        "{decision}"
    );
    assert!(!decision.contains("compression=terse"), "{decision}");

    let bodies = sent(&capture);
    let body = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("compressed content");
    assert!(body.len() < prompt.len(), "{body}");
    assert!(!body.contains("telegraphically"), "{body}");
}

/// 4. An unknown value is a 400 that lists the valid values.
#[tokio::test]
async fn an_unknown_value_returns_400_with_the_valid_list() {
    let (upstream, _capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-unknown"),
    )
    .await;

    let response = send_chat(&proxy, "free", "hello", compression_header("loud")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.expect("error body");
    assert!(body.contains("invalid_compression"), "{body}");
    for value in ["inherit", "off", "caveman", "terse", "caveman+terse"] {
        assert!(body.contains(value), "{value} missing from {body}");
    }
}

/// 6. Repeated headers are rejected, not guessed.
#[tokio::test]
async fn multiple_headers_are_rejected() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-multi"),
    )
    .await;

    let mut headers = HeaderMap::new();
    headers.append(
        HeaderName::from_static("x-lanemux-compression"),
        HeaderValue::from_static("off"),
    );
    headers.append(
        HeaderName::from_static("x-lanemux-compression"),
        HeaderValue::from_static("caveman"),
    );
    let response = send_chat(&proxy, "free", "hello", headers).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.expect("error body");
    assert!(body.contains("multiple"), "{body}");
    assert!(body.contains("caveman+terse"), "{body}");

    // A comma-joined value is the same mistake in one header line.
    let response = send_chat(&proxy, "free", "hello", compression_header("off, caveman")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    assert!(sent(&capture).is_empty(), "nothing may be dispatched");
}

/// 7. The guardrails still hold under an explicit override.
#[tokio::test]
async fn guardrails_still_hold_under_an_explicit_override() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"terse\""),
        options("m15-guard"),
    )
    .await;

    // Mostly code: the rewrite saves too little, so the original body is sent.
    let code = "```rust\nfn main() { let the_file = \"the a an\"; }\n```";
    let prompt = format!("{code}\n{code}\n{code}");
    let response = send_chat(&proxy, "free", &prompt, compression_header("caveman")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let decision = header(&response, "x-lanemux-decision");
    assert!(
        decision.contains("compression=caveman source=header"),
        "{decision}"
    );
    assert!(decision.contains("applied=false"), "{decision}");
    assert!(!decision.contains("terse"), "{decision}");
    let bodies = sent(&capture);
    assert_eq!(bodies[0]["messages"][0]["content"], json!(prompt));

    // A system prompt is untouched by default, and a negation survives.
    let system = "Please always use the the the tools.";
    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .headers(compression_header("caveman"))
        .json(&json!({
            "model": "free",
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": verbose_prompt()}
            ],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);
    let bodies = sent(&capture);
    assert_eq!(bodies[1]["messages"][0]["content"], json!(system));
    let user = bodies[1]["messages"][1]["content"]
        .as_str()
        .expect("compressed user content");
    assert!(user.contains("not"), "{user}");
    assert!(user.contains("/tmp/x"), "{user}");
    assert!(!user.contains("telegraphically"), "{user}");
}

/// 8. `-raw` model ids are the same routing policy with compression off.
#[tokio::test]
async fn raw_model_ids_disable_compression_without_changing_routing() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-raw"),
    )
    .await;

    let prompt = verbose_prompt();
    for model in ["free-raw", "free-smart-raw", "low-smart-raw"] {
        let response = send_chat(&proxy, model, &prompt, HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        let decision = header(&response, "x-lanemux-decision");
        assert!(
            decision.contains("compression=off source=model-id"),
            "{model}: {decision}"
        );
        assert!(!decision.contains("source=global"), "{model}: {decision}");
        assert_eq!(header(&response, "x-lanemux-compression"), "off", "{model}");
    }

    let bodies = sent(&capture);
    assert_eq!(bodies.len(), 3);
    for body in bodies {
        assert_eq!(body["messages"][0]["content"], json!(prompt));
    }

    // The picker can see every twin, and the compressed ids are unchanged.
    let models: Value = reqwest::Client::new()
        .get(format!("{proxy}/models"))
        .bearer_auth(common::KEY)
        .send()
        .await
        .expect("models request")
        .json()
        .await
        .expect("models JSON");
    let ids = models["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect::<Vec<_>>();
    for id in [
        "auto-raw",
        "free-raw",
        "free-smart-raw",
        "low-raw",
        "low-smart-raw",
        "best-raw",
    ] {
        assert!(ids.contains(&id), "{id} missing from {ids:?}");
    }
    assert!(ids.contains(&"free"), "{ids:?}");
    assert!(!ids.contains(&"free--raw"), "{ids:?}");
}

/// `inherit` on a `-raw` id still means the model-id override.
#[tokio::test]
async fn inherit_on_a_raw_model_id_uses_the_model_id_override() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-raw-inherit"),
    )
    .await;

    let prompt = verbose_prompt();
    let response = send_chat(&proxy, "free-raw", &prompt, compression_header("inherit")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "x-lanemux-decision").contains("compression=off source=model-id"),
        "{}",
        header(&response, "x-lanemux-decision")
    );
    assert_eq!(sent(&capture)[0]["messages"][0]["content"], json!(prompt));
}

/// A header policy is more specific than a `-raw` id.
#[tokio::test]
async fn an_explicit_header_wins_over_a_raw_model_id() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "enabled = true\nmode = \"caveman\""),
        options("m15-header-raw"),
    )
    .await;

    let prompt = verbose_prompt();
    let response = send_chat(&proxy, "free-raw", &prompt, compression_header("caveman")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "x-lanemux-decision").contains("compression=caveman source=header"),
        "{}",
        header(&response, "x-lanemux-decision")
    );
    let bodies = sent(&capture);
    let body = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("compressed content");
    assert!(body.len() < prompt.len(), "{body}");
}

/// 9. `init` can choose the install-time default.
#[test]
fn init_renders_the_chosen_compression_default() {
    use lanemux::config::AuthMode;
    use lanemux::setup::{
        CompressionDefault, lanemux_client_block, lanemux_client_block_for,
        lanemux_client_block_with_raw, render_config_with_compression,
    };

    let inherit =
        render_config_with_compression(&[], false, false, None, CompressionDefault::Inherit);
    assert!(inherit.contains("enabled = true"), "{inherit}");
    assert!(inherit.contains("mode = \"caveman\""), "{inherit}");

    let off = render_config_with_compression(&[], false, false, None, CompressionDefault::Off);
    assert!(off.contains("enabled = false"), "{off}");
    assert!(off.contains("mode = \"none\""), "{off}");

    let terse = render_config_with_compression(&[], false, false, None, CompressionDefault::Terse);
    assert!(terse.contains("enabled = true"), "{terse}");
    assert!(terse.contains("mode = \"terse\""), "{terse}");

    // The block init writes carries the seven selectable ids, including the
    // raw twins, and no credential plumbing in trust mode.
    let written = lanemux_client_block();
    let text = serde_json::to_string(&written).expect("block JSON");
    assert!(!text.contains("\"env\""), "{text}");
    assert!(!text.contains("LANEMUX_KEY"), "{text}");
    let models = written["models"].as_object().expect("models");
    assert_eq!(models.len(), 7, "{models:?}");
    for id in [
        "auto", "free", "free-raw", "low", "low-raw", "best", "best-raw",
    ] {
        assert!(models.contains_key(id), "{id} missing from {models:?}");
    }
    assert!(!models.contains_key("auto-raw"), "{models:?}");
    assert_eq!(models["free"]["name"], "Free (compressed)");
    assert_eq!(models["free-raw"]["name"], "Free (raw prompt)");

    // With bearer auth the block keeps the env reference.
    let bearer = lanemux_client_block_for(AuthMode::Bearer);
    let text = serde_json::to_string(&bearer).expect("bearer block JSON");
    assert!(text.contains("\"env\""), "{text}");
    assert!(text.contains("LANEMUX_KEY"), "{text}");

    // The documented block is now the same seven-entry object, not a fragment.
    let documented = lanemux_client_block_with_raw();
    assert_eq!(documented, written);
    let parsed: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(parsed["name"], "Lanemux");
    assert_eq!(
        parsed["package"],
        "@opencode/ai/providers/openai-compatible"
    );
}

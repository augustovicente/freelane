//! M9b: the compression lever end to end — mode resolution, headers, request
//! log and the master switch.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use lanemux::server::{AdmissionMode, BootstrapOptions};
use lanemux::store::Database;

const FIXED_RESPONSE: &str = r#"{"id":"chatcmpl-m9b","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}}"#;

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

fn config(upstream: &str, default_mode: &str, extra: &str) -> String {
    format!(
        r#"
[router]
default_mode = "{default_mode}"

{extra}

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

fn options(tag: &str, store: &std::path::Path) -> BootstrapOptions {
    BootstrapOptions {
        store_path: Some(store.to_path_buf()),
        admission: AdmissionMode::Off,
        ..common::test_options(tag)
    }
}

#[tokio::test]
async fn caveman_compresses_routes_and_reports_before_after_saved() {
    let (upstream, capture) = spawn_capture().await;
    let store = common::unique_store_path("m9b-caveman");
    let (proxy, _handle, state) = common::start_proxy_with(
        &config(&upstream, "free", ""),
        options("m9b-caveman", &store),
    )
    .await;

    let prompt = verbose_prompt();
    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&json!({
            "model": "caveman",
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);

    let compression = response
        .headers()
        .get("x-lanemux-compression")
        .and_then(|value| value.to_str().ok())
        .expect("compression header")
        .to_owned();
    assert!(compression.starts_with("caveman "), "{compression}");
    assert!(compression.contains("before="), "{compression}");
    assert!(compression.contains("after="), "{compression}");
    assert!(compression.contains("saved="), "{compression}");

    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .expect("decision header")
        .to_owned();
    assert!(decision.contains("mode=caveman"), "{decision}");
    assert!(decision.contains("compression=caveman"), "{decision}");

    let sent = capture.bodies.lock().expect("capture lock")[0].clone();
    let sent_text = sent["messages"][0]["content"]
        .as_str()
        .expect("compressed content");
    assert!(sent_text.len() < prompt.len(), "{sent_text}");
    assert!(sent_text.contains("not"), "{sent_text}");
    assert!(sent_text.contains("/tmp/x"), "{sent_text}");

    state.runtime.flush();
    let database = Database::open_readonly(&store).expect("read request log");
    let record = database
        .recent_requests(1)
        .expect("requests")
        .pop()
        .expect("one request");
    let logged = record.compression.expect("compression in request log");
    assert!(
        logged.starts_with("compression=caveman before="),
        "{logged}"
    );
    assert!(logged.contains("after="), "{logged}");
}

#[tokio::test]
async fn the_master_switch_suppresses_every_mode_and_says_off() {
    let (upstream, capture) = spawn_capture().await;
    let store = common::unique_store_path("m9b-off");
    let (proxy, _handle, state) = common::start_proxy_with(
        &config(&upstream, "caveman", "[compression]\nenabled = false"),
        options("m9b-off", &store),
    )
    .await;

    let prompt = verbose_prompt();
    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&json!({
            "model": "caveman",
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(
        response
            .headers()
            .get("x-lanemux-compression")
            .and_then(|value| value.to_str().ok()),
        Some("off")
    );
    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .expect("decision header");
    assert!(decision.contains("compression=off"), "{decision}");

    let sent = capture.bodies.lock().expect("capture lock")[0].clone();
    assert_eq!(sent["messages"][0]["content"], json!(prompt));

    state.runtime.flush();
    let database = Database::open_readonly(&store).expect("read request log");
    let record = database
        .recent_requests(1)
        .expect("requests")
        .pop()
        .expect("one request");
    assert_eq!(record.compression.as_deref(), Some("compression=off"));
}

#[tokio::test]
async fn terse_appends_one_directive_and_is_visible_in_the_decision() {
    let (upstream, capture) = spawn_capture().await;
    let store = common::unique_store_path("m9b-terse");
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(
            &upstream,
            "free",
            "[modes.terse-test]\ncompression = \"terse\"",
        ),
        options("m9b-terse", &store),
    )
    .await;

    let response = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&json!({
            "model": "terse-test",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), StatusCode::OK);
    let decision = response
        .headers()
        .get("x-lanemux-decision")
        .and_then(|value| value.to_str().ok())
        .expect("decision header");
    assert!(decision.contains("compression=terse"), "{decision}");
    assert_eq!(
        response
            .headers()
            .get("x-lanemux-compression")
            .and_then(|value| value.to_str().ok()),
        Some("terse")
    );

    let sent = capture.bodies.lock().expect("capture lock")[0].clone();
    let system = sent["messages"][0]["content"]
        .as_str()
        .expect("appended system directive");
    assert!(system.contains("telegraphically"), "{system}");
}

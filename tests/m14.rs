//! M14: compression is one global setting and `caveman` is no longer a mode.

mod common;

use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use lanemux::server::{AdmissionMode, BootstrapOptions};

const FIXED_RESPONSE: &str = r#"{"id":"chatcmpl-m14","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}}"#;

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

fn options(tag: &str) -> BootstrapOptions {
    BootstrapOptions {
        admission: AdmissionMode::Off,
        ..common::test_options(tag)
    }
}

async fn send_chat(proxy: &str, model: &str, prompt: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .bearer_auth(common::KEY)
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": 64
        }))
        .send()
        .await
        .expect("proxy request")
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

// ---- log capture --------------------------------------------------------

static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

#[derive(Clone)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("logs lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn logs() -> Arc<Mutex<Vec<u8>>> {
    let logs = LOGS
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone();
    let _ = tracing_subscriber::fmt()
        .with_writer(LogCapture(logs.clone()))
        .with_ansi(false)
        .try_init();
    logs
}

fn log_text(logs: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&logs.lock().expect("logs lock")).into_owned()
}

// ---- tests --------------------------------------------------------------

#[tokio::test]
async fn free_low_and_best_all_compress_and_report_before_after() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&upstream, "free", ""), options("m14-all-modes")).await;

    let prompt = verbose_prompt();
    for mode in ["free", "low", "best"] {
        let response = send_chat(&proxy, mode, &prompt).await;
        assert_eq!(response.status(), StatusCode::OK, "mode {mode}");

        let compression = header(&response, "x-lanemux-compression");
        assert!(compression.starts_with("caveman "), "{mode}: {compression}");
        assert!(compression.contains("before="), "{mode}: {compression}");
        assert!(compression.contains("after="), "{mode}: {compression}");
        assert!(compression.contains("saved="), "{mode}: {compression}");

        let decision = header(&response, "x-lanemux-decision");
        assert!(decision.contains(&format!("mode={mode}")), "{decision}");
        assert!(decision.contains("compression=caveman"), "{decision}");
    }

    let sent = capture.bodies.lock().expect("capture lock").clone();
    assert_eq!(sent.len(), 3);
    for body in sent {
        let text = body["messages"][0]["content"]
            .as_str()
            .expect("compressed content");
        assert!(text.len() < prompt.len(), "{text}");
    }
}

#[tokio::test]
async fn the_master_switch_stops_compression_in_every_mode() {
    let (upstream, capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "free", "[compression]\nenabled = false"),
        options("m14-off"),
    )
    .await;

    let prompt = verbose_prompt();
    for mode in ["free", "low", "best"] {
        let response = send_chat(&proxy, mode, &prompt).await;
        assert_eq!(response.status(), StatusCode::OK, "mode {mode}");
        assert_eq!(header(&response, "x-lanemux-compression"), "off");
        assert!(
            header(&response, "x-lanemux-decision").contains("compression=off"),
            "{}",
            header(&response, "x-lanemux-decision")
        );
    }

    let sent = capture.bodies.lock().expect("capture lock").clone();
    assert_eq!(sent.len(), 3);
    for body in sent {
        assert_eq!(body["messages"][0]["content"], json!(prompt));
    }
}

#[tokio::test]
async fn the_removed_caveman_ids_are_absent_and_return_400() {
    let (upstream, _capture) = spawn_capture().await;
    let (proxy, _handle, _state) =
        common::start_proxy_with(&config(&upstream, "free", ""), options("m14-models")).await;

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
    assert!(!ids.contains(&"caveman"), "{ids:?}");
    assert!(!ids.iter().any(|id| id.starts_with("caveman-")), "{ids:?}");

    for model in ["caveman", "caveman-fast"] {
        let response = send_chat(&proxy, model, "hello").await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{model} must not be a 404 or a silent fallback"
        );
        let body = response.text().await.expect("error body");
        assert!(body.contains("available modes"), "{body}");
        assert!(body.contains("free"), "{body}");
    }
}

#[tokio::test]
async fn a_stale_caveman_default_mode_loads_with_a_warning_and_serves_as_free() {
    let logs = logs();
    let (upstream, _capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "caveman", ""),
        options("m14-stale-default"),
    )
    .await;

    let response = send_chat(&proxy, "auto", &verbose_prompt()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let decision = header(&response, "x-lanemux-decision");
    assert!(decision.contains("mode=free"), "{decision}");

    let text = log_text(&logs);
    assert!(
        text.contains("no longer a mode") && text.contains("falls back to \"free\""),
        "{text}"
    );
}

#[tokio::test]
async fn a_per_mode_compression_field_loads_with_a_warning_and_has_no_effect() {
    let logs = logs();
    let (upstream, _capture) = spawn_capture().await;
    let (proxy, _handle, _state) = common::start_proxy_with(
        &config(&upstream, "free", "[modes.low]\ncompression = \"terse\""),
        options("m14-legacy-field"),
    )
    .await;

    let response = send_chat(&proxy, "low", &verbose_prompt()).await;
    assert_eq!(response.status(), StatusCode::OK);
    // The mode's `terse` line is gone; the global default (`caveman`) wins.
    let compression = header(&response, "x-lanemux-compression");
    assert!(compression.starts_with("caveman "), "{compression}");
    assert!(!compression.contains("terse"), "{compression}");

    let text = log_text(&logs);
    assert!(
        text.contains("moved to the global `[compression]` table and is ignored"),
        "{text}"
    );
}

#[test]
fn init_renders_the_global_compression_block() {
    let config = lanemux::setup::render_config(&[], false, false, None);
    assert!(config.contains("[compression]"), "{config}");
    assert!(config.contains("enabled = true"), "{config}");
    assert!(config.contains("mode = \"caveman\""), "{config}");
    assert!(config.contains("min_saving = 0.15"), "{config}");
    assert!(config.contains("compress_system = false"), "{config}");
}

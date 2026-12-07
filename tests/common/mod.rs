#![allow(dead_code)]

//! Shared harness for the proxy integration tests. Everything is local: no
//! credentials and no external network.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use lanemux::clock::SystemClock;
use lanemux::config::Config;
use lanemux::secret::Secret;
use lanemux::server::{AdmissionMode, AppState, BootstrapOptions, bootstrap_with, build_router};

pub const KEY: &str = "test-client-key";

pub async fn spawn(app: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let address = listener.local_addr().expect("test server address");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve test app");
    });
    (format!("http://{address}"), handle)
}

/// A URL that is guaranteed to have nothing listening on it.
pub async fn dead_base_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind unused port");
    let address = listener.local_addr().expect("unused address");
    drop(listener);
    format!("http://{address}/v1")
}

/// A unique database path under the project's test tmp directory, so parallel
/// tests never share state and nothing lands in the real platform directory.
pub fn unique_store_path(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&directory).expect("create test tmp dir");
    let index = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = directory.join(format!("{tag}-{}-{index}.db", std::process::id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

pub fn test_options(tag: &str) -> BootstrapOptions {
    BootstrapOptions {
        clock: Arc::new(SystemClock),
        store_path: Some(unique_store_path(tag)),
        models_dev: None,
        fetch_models_dev: false,
        admission: AdmissionMode::Off,
        notifier: None,
    }
}

pub async fn start_proxy(config: &str) -> (String, JoinHandle<()>, AppState) {
    start_proxy_with(config, test_options("proxy")).await
}

pub async fn start_proxy_with(
    config: &str,
    options: BootstrapOptions,
) -> (String, JoinHandle<()>, AppState) {
    let config = Config::parse(config).expect("test config");
    let state = bootstrap_with(config, Secret::new(KEY), options)
        .await
        .expect("proxy bootstrap");
    let (base, handle) = spawn(build_router(state.clone())).await;
    (format!("{base}/v1"), handle, state)
}

pub fn config_for(provider: &str, upstream: &str, free_rule: &str) -> String {
    format!(
        r#"
[router]
default_mode = "free"

[providers.{provider}]
base_url = "{upstream}"
auth = {{ type = "none" }}
free = {free_rule}
"#
    )
}

pub fn model(id: &str, context: u64, free: bool, tools: bool) -> Value {
    json!({
        "id": id,
        "context_length": context,
        "pricing": if free {
            json!({"prompt": "0", "completion": "0"})
        } else {
            json!({"prompt": "0.001", "completion": "0.002"})
        },
        "supported_parameters": if tools {
            json!(["tools", "response_format"])
        } else {
            json!([])
        }
    })
}

pub fn models_router(models: Vec<Value>) -> Router {
    Router::new().route(
        "/v1/models",
        get(move || {
            let models = models.clone();
            async move { Json(json!({"data": models})) }
        }),
    )
}

pub fn sse(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(body)
        .expect("SSE response")
}

pub fn json_response(body: Bytes) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("JSON response")
}

/// Health state for the streaming test: the second chunk is released only
/// after the client has observed the first one.
#[derive(Default)]
pub struct StreamGate {
    pub release: tokio::sync::Notify,
    pub finished: AtomicBool,
}

pub async fn slow_stream(State(gate): State<Arc<StreamGate>>) -> Response {
    let gate = gate.clone();
    let stream = stream::unfold(0u8, move |step| {
        let gate = gate.clone();
        async move {
            match step {
                0 => Some((
                    Ok::<_, io::Error>(Bytes::from_static(b"data: {\"n\":1}\n\n")),
                    1,
                )),
                1 => {
                    gate.release.notified().await;
                    gate.finished.store(true, Ordering::SeqCst);
                    Some((
                        Ok(Bytes::from_static(b"data: {\"n\":2}\n\ndata: [DONE]\n\n")),
                        2,
                    ))
                }
                _ => None,
            }
        }
    });
    sse(Body::from_stream(stream))
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// An endless stream that records when its body is dropped. The guard lives
/// inside the stream, so the drop is only observed when the proxy cancels.
pub async fn endless_stream(State(dropped): State<Arc<AtomicUsize>>) -> Response {
    let guard = Arc::new(DropCounter(dropped));
    let stream = stream::unfold((0u64, guard), |(sequence, guard)| async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let chunk = format!("data: {{\"n\":{sequence}}}\n\n");
        Some((
            Ok::<_, io::Error>(Bytes::from(chunk)),
            (sequence + 1, guard),
        ))
    });
    sse(Body::from_stream(stream))
}

pub async fn wait_for(counter: &AtomicUsize, expected_at_least: usize) -> bool {
    for _ in 0..100 {
        if counter.load(Ordering::SeqCst) >= expected_at_least {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

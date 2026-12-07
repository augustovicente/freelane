mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::json;

use common::{model, models_router, spawn};

/// Kill the gateway even if an assertion fails.
struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind free port");
    listener.local_addr().expect("free port address").port()
}

async fn tool_stream() -> axum::response::Response {
    const SSE: &[u8] = b"data: {\"id\":\"chatcmpl-serve\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_serve\",\"type\":\"function\",\"function\":{\"name\":\"get_time\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from(Bytes::from_static(SSE)))
        .expect("stream response")
}

fn write_config(contents: &str, port: u16) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&directory).expect("create test tmp dir");
    let path = directory.join(format!("serve-{}-{port}.toml", std::process::id()));
    std::fs::write(&path, contents).expect("write test config");
    path
}

/// The real binary, not just the router in-process: `lanemux serve` against a
/// fake upstream must proxy a streamed tool-calling request.
#[tokio::test]
async fn lanemux_serve_proxies_a_streamed_tool_call() {
    let upstream = models_router(vec![model("serve-model", 131_072, true, true)])
        .route("/v1/chat/completions", post(tool_stream));
    let (upstream_base, _upstream) = spawn(upstream).await;

    let port = free_port().await;
    let config = format!(
        r#"
[server]
port = {port}
bind = "127.0.0.1"

[router]
default_mode = "free"

[providers.acme]
base_url = "{upstream_base}/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
"#
    );
    let config_path = write_config(&config, port);

    let child = Command::new(env!("CARGO_BIN_EXE_lanemux"))
        .arg("serve")
        .arg("--config")
        .arg(&config_path)
        .env("LANEMUX_KEY", "serve-test-key")
        .env("RUST_LOG", "warn")
        .env("LANEMUX_MODELS_DEV", "off")
        .env("LANEMUX_ADMISSION", "off")
        .env(
            "LANEMUX_STATE_DIR",
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join(format!("serve-state-{}", std::process::id())),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lanemux serve");
    let _gateway = Gateway(child);

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let mut ready = false;
    for _ in 0..100 {
        match client
            .get(format!("{base}/_system/health"))
            .bearer_auth("serve-test-key")
            .send()
            .await
        {
            Ok(response) if response.status() == StatusCode::OK => {
                ready = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(ready, "lanemux serve did not become ready on {base}");

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("serve-test-key")
        .json(&json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what time is it?"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_time",
                    "parameters": {"type": "object", "properties": {}}
                }
            }],
            "stream": true
        }))
        .send()
        .await
        .expect("serve request");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.expect("stream body");
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("tool_calls"), "{text}");
    assert!(text.contains("get_time"), "{text}");

    let _ = std::fs::remove_file(&config_path);
}

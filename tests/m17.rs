//! M17: loopback trust mode for clients that cannot send a header.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;

const NONE_LOOPBACK: &str = r#"
[server]
bind = "127.0.0.1"
auth = "none"

[router]
default_mode = "free"
"#;

const BEARER_LOOPBACK: &str = r#"
[server]
bind = "127.0.0.1"
auth = "bearer"

[router]
default_mode = "free"
"#;

/// 1 + 3. Trust mode needs no header, and a browser context is refused.
#[tokio::test]
async fn auth_none_serves_without_a_header_and_refuses_origin() {
    let (base, _server, _state) = common::start_proxy(NONE_LOOPBACK).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/models"))
        .send()
        .await
        .expect("models without a key");
    assert_eq!(response.status(), StatusCode::OK);

    let response = client
        .get(format!("{base}/models"))
        .header("origin", "https://evil.example")
        .send()
        .await
        .expect("origin request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = response.json().await.expect("origin error json");
    assert_eq!(body["error"]["code"], "origin_not_allowed");

    // Even a well-formed bearer is not special in trust mode; the Origin check
    // happens first.
    let response = client
        .get(format!("{base}/models"))
        .bearer_auth(common::KEY)
        .header("origin", "https://evil.example")
        .send()
        .await
        .expect("origin request with bearer");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // The guard is global: even a route that does not exist cannot answer a
    // browser context.
    let response = client
        .get(format!("{base}/no-such-route"))
        .header("origin", "https://evil.example")
        .send()
        .await
        .expect("origin request to fallback");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// 4. Bearer mode is exactly as strict as before.
#[tokio::test]
async fn bearer_mode_still_rejects_missing_and_wrong_keys() {
    let (base, _server, _state) = common::start_proxy(BEARER_LOOPBACK).await;
    let client = reqwest::Client::new();

    let missing = client
        .get(format!("{base}/models"))
        .send()
        .await
        .expect("missing key");
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

    let wrong = client
        .get(format!("{base}/models"))
        .bearer_auth("not-the-key")
        .send()
        .await
        .expect("wrong key");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    let correct = client
        .get(format!("{base}/models"))
        .bearer_auth(common::KEY)
        .send()
        .await
        .expect("correct key");
    assert_eq!(correct.status(), StatusCode::OK);
}

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_config(tag: &str, contents: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&directory).expect("create test tmp dir");
    let path = directory.join(format!("m17-{tag}-{}.toml", std::process::id()));
    std::fs::write(&path, contents).expect("write test config");
    path
}

fn serve(config: &std::path::Path, key: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lanemux"));
    command
        .arg("serve")
        .arg("--config")
        .arg(config)
        .env("RUST_LOG", "warn")
        .env("LANEMUX_MODELS_DEV", "off")
        .env("LANEMUX_ADMISSION", "off")
        .env(
            "LANEMUX_STATE_DIR",
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join("m17-state"),
        );
    match key {
        Some(key) => command.env("LANEMUX_KEY", key),
        None => command.env_remove("LANEMUX_KEY"),
    };
    command.output().expect("run lanemux serve")
}

/// 2. A keyless gateway must refuse a non-loopback bind, with a clear error.
#[test]
fn auth_none_refuses_a_non_loopback_bind() {
    let config = write_config(
        "wide",
        r#"
[server]
bind = "0.0.0.0"
auth = "none"

[router]
default_mode = "free"
"#,
    );
    let output = serve(&config, None);
    assert!(!output.status.success(), "serve unexpectedly started");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("loopback"), "{stderr}");
    assert!(stderr.contains("0.0.0.0"), "{stderr}");
}

/// Trust mode does not depend on a provisioned client key at all.
#[tokio::test]
async fn auth_none_starts_without_a_client_key() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("free port");
    let port = listener.local_addr().expect("free port address").port();
    drop(listener);

    let config = write_config(
        "keyless",
        &format!(
            r#"
[server]
port = {port}
bind = "127.0.0.1"
auth = "none"

[router]
default_mode = "free"
"#
        ),
    );
    let child = Command::new(env!("CARGO_BIN_EXE_lanemux"))
        .arg("serve")
        .arg("--config")
        .arg(&config)
        .env_remove("LANEMUX_KEY")
        .env("RUST_LOG", "warn")
        .env("LANEMUX_MODELS_DEV", "off")
        .env("LANEMUX_ADMISSION", "off")
        .env(
            "LANEMUX_STATE_DIR",
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join(format!("m17-keyless-state-{}", std::process::id())),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn keyless gateway");
    let _gateway = Gateway(child);

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let mut ready = false;
    for _ in 0..100 {
        match client.get(format!("{base}/v1/models")).send().await {
            Ok(response) if response.status() == StatusCode::OK => {
                ready = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(ready, "keyless gateway did not serve on {base}");
}

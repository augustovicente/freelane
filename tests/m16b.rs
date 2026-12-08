//! M16b: `dashboard --once` end to end against a fake local `/_system/*`
//! server. Loopback only; no external network and no terminal.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use lanemux::stats::{
    LatencyView, ModeStatsView, ProviderStatsView, QuotaView, StatsResponse, TodayView, TotalsView,
};

const KEY: &str = "m16b-test-key";

fn temp_file(tag: &str, extension: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&directory).expect("test tmp dir");
    let index = COUNTER.fetch_add(1, Ordering::SeqCst);
    directory.join(format!("{tag}-{}-{index}.{extension}", std::process::id()))
}

fn stats(port: u16) -> StatsResponse {
    StatsResponse {
        status: "ok".to_owned(),
        bind: format!("127.0.0.1:{port}"),
        started_at: "2026-12-08T00:00:00Z".to_owned(),
        uptime_seconds: 7_440,
        window_seconds: 60,
        rpm: 41.0,
        latency: LatencyView {
            p50_ms: 800,
            p95_ms: 3_100,
        },
        totals: TotalsView {
            requests: 221,
            errors: 3,
            error_rate: 0.0136,
            spend_usd: 0.0004,
            compressed_share: 0.61,
            saved_tokens: 18_000,
            avg_latency_ms: 900.0,
        },
        today: TodayView {
            requests: 221,
            errors: 3,
            spend_usd: 0.0004,
        },
        providers: vec![ProviderStatsView {
            id: "demo".to_owned(),
            state: "ok".to_owned(),
            quota: Some(QuotaView {
                kind: "monthly".to_owned(),
                used: 168,
                limit: Some(200),
                remaining: Some(32),
                reset_at: "2027-01-01T00:00:00Z".to_owned(),
            }),
            quotas: Vec::new(),
            rpm: 2.0,
            requests: 120,
            errors: 0,
            error_rate: 0.0,
            last_error: None,
        }],
        modes: vec![ModeStatsView {
            id: "free".to_owned(),
            requests: 182,
            spend_usd: 0.0,
            compressed_share: 0.61,
            saved_tokens: 14_200,
            avg_latency_ms: 900.0,
        }],
    }
}

fn decisions() -> Value {
    json!({
        "decisions": [{
            "id": 1,
            "at": "2026-12-08T14:32:07Z",
            "session": null,
            "provider": "demo",
            "model": "gpt-4.1",
            "mode": "free",
            "mode_from": null,
            "score": 0.895,
            "why": ["quality", "headroom"],
            "degraded": [],
            "hedge": null,
            "compression": "compression=terse",
        }]
    })
}

async fn fake_gateway() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake gateway");
    let port = listener.local_addr().expect("fake address").port();
    let stats = stats(port);
    let app = Router::new()
        .route(
            "/_system/stats",
            get(move || {
                let stats = stats.clone();
                async move { Json(stats) }
            }),
        )
        .route("/_system/decisions", get(|| async { Json(decisions()) }));
    let handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve fake gateway");
    });
    (port, handle)
}

fn write_config(port: u16) -> PathBuf {
    let path = temp_file("m16b-config", "toml");
    let mut file = std::fs::File::create(&path).expect("config file");
    writeln!(
        file,
        "[server]\nbind = \"127.0.0.1\"\nport = {port}\n\n[dashboard]\nhistory = 10\n"
    )
    .expect("write config");
    path
}

async fn run_once(config: &std::path::Path, width: u16, once_flag: &str) -> std::process::Output {
    let config = config.to_path_buf();
    let once_flag = once_flag.to_owned();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_lanemux"))
            .args([
                "dashboard",
                once_flag.as_str(),
                "--width",
                &width.to_string(),
                "--config",
                config.to_str().expect("utf-8 config path"),
            ])
            .env("LANEMUX_KEY", KEY)
            .env("LANEMUX_MODELS_DEV", "off")
            .output()
            .expect("run lanemux dashboard")
    })
    .await
    .expect("join the dashboard process")
}

#[tokio::test]
async fn once_renders_a_real_frame_and_exits_zero() {
    let (port, handle) = fake_gateway().await;
    let config = write_config(port);

    let output = run_once(&config, 100, "--once").await;
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "exit {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("lanemux"), "{stdout}");
    assert!(stdout.contains(&format!("127.0.0.1:{port}")), "{stdout}");
    assert!(stdout.contains("demo"), "{stdout}");
    assert!(stdout.contains("free"), "{stdout}");
    assert!(stdout.contains("demo/gpt-4.1"), "{stdout}");
    assert!(stdout.contains("q quit"), "{stdout}");
    assert!(
        stdout.contains("PROVIDER") && stdout.contains("MODE"),
        "{stdout}"
    );

    handle.abort();
}

#[tokio::test]
async fn snapshot_alias_renders_not_serving_and_still_exits_zero() {
    // Bind and drop a port so nothing is listening.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("pick dead port");
    let port = listener.local_addr().expect("dead address").port();
    drop(listener);
    let config = write_config(port);

    let output = run_once(&config, 100, "--snapshot").await;
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "exit {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("not serving"), "{stdout}");
    assert!(
        stdout.contains(&format!("http://127.0.0.1:{port}/_system/stats")),
        "{stdout}"
    );
    assert!(stdout.contains("last successful sample: never"), "{stdout}");
}

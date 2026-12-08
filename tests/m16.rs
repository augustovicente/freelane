mod common;

// M16: `/_system/stats` and the dashboard's data path. Everything is local:
// fake upstreams on loopback, a manual clock and a temporary database. No
// external network and no terminal.

use std::sync::Arc;

use serde_json::Value;
use tokio::task::JoinHandle;

use lanemux::clock::{Clock, ManualClock};
use lanemux::config::Config;
use lanemux::secret::Secret;
use lanemux::server::{AdmissionMode, AppState, BootstrapOptions, bootstrap_with, build_router};
use lanemux::stats::StatsResponse;
use lanemux::store::RequestRecord;

use common::{KEY, model, models_router, spawn, unique_store_path};

const NOW: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z

fn options(tag: &str, clock: Arc<ManualClock>) -> BootstrapOptions {
    BootstrapOptions {
        clock: clock as Arc<dyn Clock>,
        store_path: Some(unique_store_path(tag)),
        models_dev: None,
        fetch_models_dev: false,
        admission: AdmissionMode::Off,
        notifier: None,
    }
}

fn config(upstream: &str) -> String {
    format!(
        r#"
[router]
default_mode = "low"

[dashboard]
interval_ms = 750
history = 12

[providers.copilot]
base_url = "{upstream}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
limits = {{ monthly = 200, rpd = 100 }}

[providers.opencode]
base_url = "{upstream}"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
limits = {{ rpd = 50 }}
"#
    )
}

#[allow(clippy::too_many_arguments)]
fn request(
    at: i64,
    provider: &str,
    model: &str,
    mode: &str,
    latency_ms: u64,
    cost_usd: Option<f64>,
    outcome: &str,
    compression: Option<&str>,
) -> RequestRecord {
    RequestRecord {
        at,
        provider: provider.to_owned(),
        model: model.to_owned(),
        mode: Some(mode.to_owned()),
        prompt_tokens: Some(100),
        completion_tokens: Some(10),
        cost_usd,
        estimated: false,
        latency_ms: Some(latency_ms),
        outcome: outcome.to_owned(),
        compression: compression.map(str::to_owned),
    }
}

async fn start() -> (String, JoinHandle<()>, AppState, Arc<ManualClock>) {
    let upstream = format!(
        "{}/v1",
        spawn(models_router(vec![
            model("gpt-4.1", 128_000, true, true),
            model("gpt-4o", 128_000, true, true),
        ]))
        .await
        .0
    );
    let clock = Arc::new(ManualClock::new(NOW));
    let config = Config::parse(&config(&upstream)).expect("m16 config");
    assert_eq!(config.dashboard.interval_ms, 750);
    assert_eq!(config.dashboard.history, 12);
    let state = bootstrap_with(config, Secret::new(KEY), options("m16", clock.clone()))
        .await
        .expect("m16 bootstrap");
    let (base, handle) = spawn(build_router(state.clone())).await;
    (base, handle, state, clock)
}

async fn get_json(url: &str) -> Value {
    let response = reqwest::Client::new()
        .get(url)
        .header("authorization", format!("Bearer {KEY}"))
        .send()
        .await
        .expect("stats request");
    assert!(
        response.status().is_success(),
        "stats endpoint returned {}",
        response.status()
    );
    let text = response.text().await.expect("stats body");
    serde_json::from_str(&text).expect("stats json")
}

#[tokio::test]
async fn stats_aggregates_recorded_requests_including_a_quiet_provider() {
    let (base, handle, state, clock) = start().await;
    let origin = base.trim_end_matches("/v1").to_owned();

    state.runtime.record_request(request(
        NOW + 1_000,
        "copilot",
        "gpt-4.1",
        "free",
        100,
        None,
        "ok",
        Some("compression=caveman before=1000 after=400 saved=60% applied=true"),
    ));
    state.runtime.record_request(request(
        NOW + 2_000,
        "copilot",
        "gpt-4o",
        "free",
        300,
        None,
        "ok",
        Some("compression=terse"),
    ));
    state.runtime.record_request(request(
        NOW + 3_000,
        "copilot",
        "gpt-4.1",
        "low",
        900,
        Some(0.0004),
        "error:rate_limit",
        None,
    ));
    // A hedge arm that lost is not a user request and must not be counted.
    state.runtime.record_request(request(
        NOW + 4_000,
        "copilot",
        "gpt-4o",
        "low",
        500,
        None,
        "hedge_lost",
        None,
    ));
    clock.advance_ms(10_000);

    let body = get_json(&format!("{origin}/_system/stats")).await;

    // Shape the web dashboard will reuse unchanged.
    assert!(body["bind"].as_str().unwrap().starts_with("127.0.0.1:"));
    assert_eq!(body["status"], "ok");
    assert_eq!(body["window_seconds"], 60);
    assert_eq!(body["uptime_seconds"], 10);

    let totals = &body["totals"];
    assert_eq!(totals["requests"], 3);
    assert_eq!(totals["errors"], 1);
    assert!((totals["error_rate"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-9);
    assert!((totals["spend_usd"].as_f64().unwrap() - 0.0004).abs() < 1e-12);
    assert!((totals["compressed_share"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-9);
    assert_eq!(totals["saved_tokens"], 600);
    assert!(
        (totals["avg_latency_ms"].as_f64().unwrap() - (100.0 + 300.0 + 900.0) / 3.0).abs() < 1e-6
    );
    assert!((body["rpm"].as_f64().unwrap() - 3.0).abs() < 1e-9);
    // 100 ms and 300 ms fall in the <=100 and <=300 buckets; p50 is an upper
    // bound, never an invented exact sample.
    assert!(body["latency"]["p50_ms"].as_u64().unwrap() >= 100);
    assert!(body["latency"]["p95_ms"].as_u64().unwrap() >= 900);

    let providers = body["providers"].as_array().unwrap();
    let copilot = providers
        .iter()
        .find(|provider| provider["id"] == "copilot")
        .expect("copilot row");
    assert_eq!(copilot["state"], "ok");
    assert_eq!(copilot["requests"], 3);
    assert_eq!(copilot["errors"], 1);
    assert_eq!(copilot["quota"]["kind"], "monthly");
    assert_eq!(copilot["quota"]["used"], 0);
    assert_eq!(copilot["quota"]["limit"], 200);
    assert_eq!(copilot["last_error"]["message"], "rate_limit");

    // Every configured provider has a row, even with zero traffic.
    let opencode = providers
        .iter()
        .find(|provider| provider["id"] == "opencode")
        .expect("opencode row despite zero traffic");
    assert_eq!(opencode["state"], "ok");
    assert_eq!(opencode["requests"], 0);
    assert_eq!(opencode["errors"], 0);
    assert_eq!(opencode["rpm"], 0.0);
    assert_eq!(opencode["quota"]["kind"], "rpd");
    assert_eq!(opencode["quota"]["limit"], 50);
    assert!(opencode["last_error"].is_null());

    let modes = body["modes"].as_array().unwrap();
    let free = modes
        .iter()
        .find(|mode| mode["id"] == "free")
        .expect("free mode row");
    assert_eq!(free["requests"], 2);
    assert_eq!(free["spend_usd"], 0.0);
    assert!((free["compressed_share"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert_eq!(free["saved_tokens"], 600);
    let low = modes
        .iter()
        .find(|mode| mode["id"] == "low")
        .expect("low mode row");
    assert_eq!(low["requests"], 1);
    assert!((low["spend_usd"].as_f64().unwrap() - 0.0004).abs() < 1e-12);

    // The same payload deserializes into the dashboard's view type.
    let decoded: StatsResponse =
        serde_json::from_value(body).expect("dashboard StatsResponse decodes");
    assert_eq!(decoded.providers.len(), 2);
    assert_eq!(decoded.modes.len(), 3);
    handle.abort();
}

#[tokio::test]
async fn stats_requires_the_client_key() {
    let (base, handle, _state, _clock) = start().await;
    let origin = base.trim_end_matches("/v1").to_owned();
    let response = reqwest::Client::new()
        .get(format!("{origin}/_system/stats"))
        .send()
        .await
        .expect("stats request");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.abort();
}

#[tokio::test]
async fn dashboard_defaults_need_no_table() {
    let config = Config::parse("").expect("default config");
    assert_eq!(config.dashboard.interval_ms, 500);
    assert_eq!(config.dashboard.history, 50);
    assert!(
        Config::parse("[dashboard]\ninterval_ms = 10\n").is_err(),
        "a poll interval under 100 ms is a config error"
    );
}

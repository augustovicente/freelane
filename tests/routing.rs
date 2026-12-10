//! M3 routing tests: normalizer, objectives, stickiness, degradation, hedging
//! gates, the golden 20×3 table, and the routing latency budget.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use lanemux::admission::Evidence;
use lanemux::catalog::{AdmissionStatus, Catalog, Endpoint, ProviderStatus};
use lanemux::clock::{Clock, ManualClock};
use lanemux::mode::{Mode, Objective, OnBudgetEnd, PriceCeiling};
use lanemux::model::{Capabilities, Pricing, UpstreamModel};
use lanemux::pricing::{PriceSource, ResolvedPrice};
use lanemux::quality::QualityTable;
use lanemux::router::{AdmissionState, Decision, RouteError, Router};
use lanemux::spec::FreeRule;

const NOW: i64 = 1_767_225_600_000;
const MTOK: f64 = 1_000_000.0;

fn caps(tools: bool, vision: bool, json_schema: bool) -> Capabilities {
    Capabilities {
        tools,
        vision,
        json_schema,
    }
}

fn price(input_per_mtok: f64, output_per_mtok: f64) -> Pricing {
    Pricing {
        prompt: input_per_mtok / MTOK,
        completion: output_per_mtok / MTOK,
    }
}

fn endpoint(
    provider: &str,
    model: &str,
    context: u64,
    pricing: Option<Pricing>,
    capabilities: Capabilities,
    text_output: bool,
) -> Endpoint {
    Endpoint {
        provider_index: 0,
        provider_id: provider.to_owned(),
        model: UpstreamModel {
            id: model.to_owned(),
            family: None,
            context_length: Some(context),
            max_output_tokens: Some(8_192),
            text_output,
            pricing,
            supported_parameters: Vec::new(),
            capabilities,
        },
        free: pricing.is_some_and(|pricing| pricing.is_zero()),
        metered: false,
        price: pricing.map(|pricing| ResolvedPrice {
            pricing,
            source: PriceSource::Provider,
        }),
        admission: AdmissionStatus::Passed,
        observed: None,
    }
}

fn provider(id: &str, reachable: bool, models: usize) -> ProviderStatus {
    ProviderStatus {
        id: id.to_owned(),
        base_url: format!("http://{id}.invalid/v1"),
        reachable,
        model_count: models,
        free_count: 0,
        error: (!reachable).then(|| "connection refused".to_owned()),
        free_rule: FreeRule::None,
        metered: false,
    }
}

fn standard_catalog() -> Catalog {
    let all = caps(true, false, true);
    let all_vision = caps(true, true, true);
    let mut endpoints = vec![
        endpoint(
            "acme",
            "gpt-4o",
            128_000,
            Some(price(2.5, 10.0)),
            all_vision,
            true,
        ),
        endpoint(
            "acme",
            "claude-3-5-sonnet",
            200_000,
            Some(price(3.0, 15.0)),
            all_vision,
            true,
        ),
        endpoint(
            "acme",
            "gemini-2-pro",
            1_000_000,
            Some(price(1.25, 5.0)),
            all_vision,
            true,
        ),
        endpoint(
            "acme",
            "grok-2",
            128_000,
            Some(price(2.0, 10.0)),
            all_vision,
            true,
        ),
        endpoint(
            "acme",
            "deepseek-chat",
            256_000,
            Some(price(0.14, 0.28)),
            all,
            true,
        ),
        endpoint(
            "acme",
            "qwen-3-32b",
            128_000,
            Some(price(0.10, 0.20)),
            all,
            true,
        ),
        endpoint(
            "acme",
            "llama-3.3-70b",
            128_000,
            Some(price(0.59, 0.79)),
            all,
            true,
        ),
        endpoint(
            "acme",
            "mistral-small",
            131_000,
            Some(price(0.20, 0.60)),
            all_vision,
            true,
        ),
        endpoint(
            "acme",
            "gemma-7b",
            8_000,
            Some(price(0.05, 0.10)),
            caps(false, false, false),
            true,
        ),
        endpoint(
            "acme",
            "free-glm",
            128_000,
            Some(price(0.0, 0.0)),
            all,
            true,
        ),
        endpoint(
            "local",
            "llama-small",
            8_192,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        ),
        endpoint(
            "apple",
            "apple-3b",
            4_096,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        ),
        endpoint(
            "audio",
            "tts-audio",
            4_096,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            false,
        ),
        endpoint(
            "acme",
            "unknown-price",
            128_000,
            None,
            caps(true, false, true),
            true,
        ),
    ];
    for (index, endpoint) in endpoints.iter_mut().enumerate() {
        endpoint.provider_index = match endpoint.provider_id.as_str() {
            "acme" => 0,
            "local" => 1,
            "apple" => 2,
            "audio" => 3,
            _ => index,
        };
    }
    Catalog {
        endpoints,
        providers: vec![
            provider("acme", true, 11),
            provider("local", true, 1),
            provider("apple", true, 1),
            provider("audio", true, 1),
            provider("dead", false, 0),
        ],
    }
}

fn modes() -> Vec<Mode> {
    vec![Mode::free(), Mode::low(), Mode::best()]
}

fn make_router(modes: Vec<Mode>, quality: QualityTable, clock: Arc<dyn Clock>) -> Router {
    Router::configured(modes, "low".to_owned(), 900, 30, quality, clock)
}

fn standard_router() -> Router {
    make_router(
        modes(),
        QualityTable::default(),
        Arc::new(ManualClock::new(NOW)),
    )
}

#[derive(Default)]
struct TestLive {
    exclusions: HashMap<(String, String), String>,
    budgets: HashMap<String, f64>,
    headroom: HashMap<String, f64>,
    scarcity: HashMap<String, f64>,
    reliability: HashMap<(String, String), f64>,
    latency: HashMap<(String, String), f64>,
}

impl AdmissionState for TestLive {
    fn exclusion(
        &self,
        provider: &str,
        model: &str,
        mode: Option<&Mode>,
        worst_case: f64,
    ) -> Option<String> {
        if let Some(reason) = self
            .exclusions
            .get(&(provider.to_owned(), model.to_owned()))
        {
            return Some(reason.clone());
        }
        if let Some(mode) = mode {
            if let Some(remaining) = self.budgets.get(mode.id.as_str()) {
                if worst_case > remaining + f64::EPSILON {
                    return Some(format!(
                        "mode `{}` budget exhausted: ${:.4} remaining",
                        mode.id, remaining
                    ));
                }
            }
        }
        None
    }

    fn reliability(&self, provider: &str, model: &str) -> f64 {
        self.reliability
            .get(&(provider.to_owned(), model.to_owned()))
            .copied()
            .unwrap_or(1.0)
    }

    fn latency_score(&self, provider: &str, model: &str) -> f64 {
        self.latency
            .get(&(provider.to_owned(), model.to_owned()))
            .copied()
            .unwrap_or(1.0)
    }

    fn headroom(&self, provider: &str) -> f64 {
        self.headroom.get(provider).copied().unwrap_or(1.0)
    }

    fn scarcity(&self, provider: &str) -> f64 {
        self.scarcity.get(provider).copied().unwrap_or(1.0)
    }

    fn budget_remaining_for(&self, mode: &Mode) -> Option<f64> {
        self.budgets.get(mode.id.as_str()).copied()
    }

    fn soonest_reset_secs(&self) -> Option<u64> {
        Some(42)
    }
}

fn choose(
    router: &Router,
    live: &dyn AdmissionState,
    catalog: &Catalog,
    model: &str,
    session: Option<&str>,
    body: &Value,
) -> Result<Decision, RouteError> {
    let request = router
        .request_with_session(model, None, session, body)
        .expect("route request");
    router.choose_with(&request, catalog, live)
}

fn tiny_body() -> Value {
    json!({"messages": [{"role": "user", "content": "hello"}]})
}

fn with_stream(mut body: Value) -> Value {
    body["stream"] = json!(true);
    body
}

fn with_tools(mut body: Value) -> Value {
    body["tools"] = json!([{
        "type": "function",
        "function": {"name": "get_time", "parameters": {"type": "object", "properties": {}}}
    }]);
    body
}

fn with_vision(mut body: Value) -> Value {
    body["messages"] = json!([{
        "role": "user",
        "content": [
            {"type": "text", "text": "what is this?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]
    }]);
    body
}

fn with_json(mut body: Value) -> Value {
    body["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "x"}});
    body
}

fn with_tool_history(mut body: Value) -> Value {
    body["messages"] = json!([
        {"role": "user", "content": "what time is it?"},
        {"role": "assistant", "content": null, "tool_calls": [{
            "id": "call_1",
            "type": "function",
            "function": {"name": "get_time", "arguments": "{}"}
        }]},
        {"role": "tool", "tool_call_id": "call_1", "content": "12:00"}
    ]);
    body
}

fn long_text(chars: usize) -> Value {
    json!({"messages": [{"role": "user", "content": "x".repeat(chars)}]})
}

fn long_vision_body(chars: usize) -> Value {
    json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "x".repeat(chars)},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
    ]}]})
}

#[derive(Clone, Copy)]
enum Expect {
    Endpoint(&'static str),
    Degraded(&'static str, &'static str),
    Error,
}

struct Shape {
    name: &'static str,
    body: Value,
    class_long: bool,
    pin: bool,
    expected: [Expect; 3],
}

fn shapes() -> Vec<Shape> {
    vec![
        Shape {
            name: "tiny",
            body: tiny_body(),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "long-context",
            body: long_text(1_200_000),
            class_long: false,
            pin: false,
            expected: [
                Expect::Error,
                Expect::Error,
                Expect::Endpoint("acme/gemini-2-pro"),
            ],
        },
        Shape {
            name: "tools",
            body: with_tools(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "vision",
            body: with_vision(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Degraded("vision", "acme/free-glm"),
                Expect::Endpoint("acme/mistral-small"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "json-schema",
            body: with_json(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "mid-tool-loop",
            body: with_tools(with_tool_history(tiny_body())),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "oversized",
            body: long_text(2_000_000),
            class_long: false,
            pin: false,
            expected: [
                Expect::Error,
                Expect::Error,
                Expect::Endpoint("acme/gemini-2-pro"),
            ],
        },
        Shape {
            name: "system-prompt",
            body: json!({"messages":[{"role":"system","content":"be terse"},{"role":"user","content":"hello"}]}),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "stream",
            body: with_stream(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "max-tokens-8192",
            body: json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":8192}),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "max-tokens-100",
            body: json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":100}),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "vision-tools",
            body: with_tools(with_vision(tiny_body())),
            class_long: false,
            pin: false,
            expected: [
                Expect::Degraded("vision", "acme/free-glm"),
                Expect::Endpoint("acme/mistral-small"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "tools-json",
            body: with_tools(with_json(tiny_body())),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "image-only",
            body: with_vision(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Degraded("vision", "acme/free-glm"),
                Expect::Endpoint("acme/mistral-small"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "array-text",
            body: json!({"messages":[{"role":"user","content":[{"type":"text","text":"hello"}]}]}),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "tool-history-no-tools",
            body: with_tool_history(tiny_body()),
            class_long: false,
            pin: false,
            expected: [
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/free-glm"),
                Expect::Endpoint("acme/claude-3-5-sonnet"),
            ],
        },
        Shape {
            name: "long-vision",
            body: long_vision_body(1_200_000),
            class_long: false,
            pin: false,
            expected: [
                Expect::Error,
                Expect::Error,
                Expect::Endpoint("acme/gemini-2-pro"),
            ],
        },
        Shape {
            name: "class-long",
            body: tiny_body(),
            class_long: true,
            pin: false,
            expected: [
                Expect::Error,
                Expect::Error,
                Expect::Endpoint("acme/gemini-2-pro"),
            ],
        },
        Shape {
            name: "pin",
            body: tiny_body(),
            class_long: false,
            pin: true,
            expected: [
                Expect::Endpoint("acme/gemini-2-pro"),
                Expect::Endpoint("acme/gemini-2-pro"),
                Expect::Endpoint("acme/gemini-2-pro"),
            ],
        },
        Shape {
            name: "empty-pool",
            body: tiny_body(),
            class_long: false,
            pin: false,
            expected: [Expect::Error, Expect::Error, Expect::Error],
        },
    ]
}

fn assert_expectation(
    name: &str,
    mode: &str,
    expectation: Expect,
    result: Result<Decision, RouteError>,
) {
    let label = format!("{name}/{mode}");
    match expectation {
        Expect::Endpoint(expected) => {
            let decision =
                result.unwrap_or_else(|error| panic!("{label}: expected {expected}, got {error}"));
            let actual = format!("{}/{}", decision.provider_id, decision.model_id);
            assert_eq!(actual, expected, "{label}: {decision:?}");
            assert!(
                decision.degraded.is_empty(),
                "{label}: unexpected degradation {:?}",
                decision.degraded
            );
        }
        Expect::Degraded(reason, expected) => {
            let decision = result
                .unwrap_or_else(|error| panic!("{label}: expected degraded {reason}, got {error}"));
            let actual = format!("{}/{}", decision.provider_id, decision.model_id);
            assert_eq!(actual, expected, "{label}: {decision:?}");
            assert!(
                decision.degraded.contains(&reason.to_owned()),
                "{label}: {:?}",
                decision.degraded
            );
            assert!(
                decision
                    .header_value()
                    .contains(&format!("degraded={reason}")),
                "{label}: {}",
                decision.header_value()
            );
        }
        Expect::Error => {
            assert!(result.is_err(), "{label}: expected a 503, got {result:?}");
        }
    }
}

#[test]
fn golden_routing_table_covers_twenty_shapes_across_three_modes() {
    let catalog = standard_catalog();
    let router = standard_router();
    let live = TestLive::default();
    let empty = Catalog {
        endpoints: Vec::new(),
        providers: vec![provider("acme", true, 0)],
    };

    let mut checked = 0;
    for shape in shapes() {
        for (index, mode) in ["free", "low", "best"].into_iter().enumerate() {
            let model = if shape.pin {
                "acme/gemini-2-pro".to_owned()
            } else if shape.class_long {
                format!("{mode}-long")
            } else {
                mode.to_owned()
            };
            let pool = if shape.name == "empty-pool" {
                &empty
            } else {
                &catalog
            };
            let result = choose(&router, &live, pool, &model, None, &shape.body);
            assert_expectation(shape.name, mode, shape.expected[index], result);
            checked += 1;
        }
    }
    assert_eq!(checked, 60, "20 shapes x 3 modes");
}

/// M19: the dry run must rank exactly what the real decision picks. The same
/// golden table and the same request bodies are used, so a drift in either the
/// ladder or the sort fails here, not just in the new command's tests.
#[test]
fn route_preview_ranks_the_golden_choice() {
    let catalog = standard_catalog();
    let live = TestLive::default();

    let mut checked = 0;
    for shape in shapes() {
        if shape.pin || shape.name == "empty-pool" {
            continue;
        }
        for mode in ["free", "low", "best"] {
            let model = if shape.class_long {
                format!("{mode}-long")
            } else {
                mode.to_owned()
            };
            let label = format!("{}/{model}", shape.name);
            // A fresh router keeps the switch memory equal for both calls.
            let router = standard_router();
            let preview = router
                .route_preview_with_body(&model, &shape.body, &catalog, &live)
                .unwrap_or_else(|error| panic!("{label}: {error}"));
            let scores = preview
                .candidates
                .iter()
                .map(|candidate| candidate.score)
                .collect::<Vec<_>>();
            let mut descending = scores.clone();
            descending.sort_by(|left, right| right.total_cmp(left));
            assert_eq!(scores, descending, "{label}: scores not descending");
            for (index, candidate) in preview.candidates.iter().enumerate() {
                assert_eq!(candidate.rank, index + 1, "{label}: rank gap");
            }
            let result = choose(&router, &live, &catalog, &model, None, &shape.body);
            match result {
                Ok(decision) => {
                    let top = preview
                        .candidates
                        .first()
                        .unwrap_or_else(|| panic!("{label}: no candidate"));
                    assert_eq!(top.rank, 1, "{label}");
                    assert_eq!(
                        (top.provider.as_str(), top.model.as_str()),
                        (decision.provider_id.as_str(), decision.model_id.as_str()),
                        "{label}"
                    );
                    assert!(
                        (top.score - decision.score).abs() < 1e-12,
                        "{label}: preview {} vs decision {}",
                        top.score,
                        decision.score
                    );
                }
                Err(_) => assert!(
                    preview.candidates.is_empty(),
                    "{label}: preview found candidates for a 503"
                ),
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 54, "18 non-pin, non-empty shapes x 3 modes");
}

#[test]
fn free_never_selects_a_paid_model_even_when_it_scores_higher() {
    let catalog = standard_catalog();
    let router = standard_router();
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &tiny_body(),
    )
    .expect("free decision");
    assert_eq!(decision.provider_id, "acme");
    assert_eq!(decision.model_id, "free-glm");
    assert_eq!(decision.price.expect("price").pricing.prompt, 0.0);
}

#[test]
fn low_respects_the_cost_ceiling_and_the_quality_floor() {
    let catalog = standard_catalog();
    let mut quality_config = HashMap::new();
    quality_config.insert("gemma".to_owned(), 0.30);
    let router = make_router(
        modes(),
        QualityTable::from_config(&quality_config),
        Arc::new(ManualClock::new(NOW)),
    );
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "low",
        None,
        &tiny_body(),
    )
    .expect("low decision");
    assert_eq!(decision.model_id, "free-glm");
    let header = decision.header_value();
    assert!(header.contains("why=cost"), "{header}");

    // A catalog whose only cheap model is below the floor must not route it.
    let below_floor = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "gemma-7b",
                128_000,
                Some(price(0.01, 0.01)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "qwen-3-32b",
                128_000,
                Some(price(0.10, 0.20)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 2)],
    };
    let decision = choose(
        &router,
        &TestLive::default(),
        &below_floor,
        "low",
        None,
        &tiny_body(),
    )
    .expect("floor decision");
    assert_eq!(decision.model_id, "qwen-3-32b");
    assert!(decision.quality >= 0.55);

    // The cheapest model whose worst case exceeds max_request_cost is out.
    let too_expensive = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "gpt-4o",
            128_000,
            Some(price(5.0, 20.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let error = choose(
        &router,
        &TestLive::default(),
        &too_expensive,
        "low",
        None,
        &tiny_body(),
    )
    .expect_err("over ceiling");
    match error {
        RouteError::NoEligible { excluded, .. } => assert!(
            excluded
                .iter()
                .any(|entry| entry.reason.contains("exceeds mode `low` ceiling")),
            "{excluded:?}"
        ),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn budget_exhaustion_degrades_low_to_free() {
    let catalog = standard_catalog();
    let router = standard_router();
    let mut live = TestLive::default();
    live.budgets.insert("low".to_owned(), 0.0);

    let decision = choose(&router, &live, &catalog, "low", None, &tiny_body()).expect("degraded");
    assert_eq!(decision.mode.as_deref(), Some("free"));
    assert_eq!(decision.mode_from.as_deref(), Some("low"));
    assert!(decision.degraded.contains(&"budget".to_owned()));
    assert_eq!(decision.model_id, "free-glm");
    let header = decision.header_value();
    assert!(header.contains("mode=low->free"), "{header}");
    assert!(header.contains("degraded=budget"), "{header}");
}

#[test]
fn unknown_price_is_absent_from_capped_modes_and_present_in_best() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "unknown-price",
            128_000,
            None,
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let router = standard_router();
    for mode in ["free", "low"] {
        let error = choose(
            &router,
            &TestLive::default(),
            &catalog,
            mode,
            None,
            &tiny_body(),
        )
        .expect_err("unknown price must be ineligible");
        match error {
            RouteError::NoEligible { excluded, .. } => assert!(
                excluded
                    .iter()
                    .any(|entry| entry.reason.contains("price unknown")),
                "{excluded:?}"
            ),
            other => panic!("unexpected error: {other:?}"),
        }
    }
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "best",
        None,
        &tiny_body(),
    )
    .expect("best admits unknown price");
    assert_eq!(decision.model_id, "unknown-price");
    assert!(decision.price.is_none());
}

#[test]
fn hedging_is_cost_gated_for_paid_arms() {
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "qwen-3-32b",
                128_000,
                Some(price(0.10, 0.20)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "deepseek",
                "deepseek-chat",
                256_000,
                Some(price(0.14, 0.28)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 1), provider("deepseek", true, 1)],
    };
    let router = standard_router();
    let body =
        with_stream(json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":100}));

    let mut generous = TestLive::default();
    generous.budgets.insert("low".to_owned(), 1.0);
    let decision = choose(&router, &generous, &catalog, "low", None, &body).expect("hedge");
    assert!(
        decision.hedge.is_some(),
        "duplicate is cheap against $1: {decision:?}"
    );

    let mut tight = TestLive::default();
    tight.budgets.insert("low".to_owned(), 0.0001);
    let decision = choose(&router, &tight, &catalog, "low", None, &body).expect("no hedge");
    assert!(
        decision.hedge.is_none(),
        "duplicate {:?} must not race 20% of $0.0001",
        decision.hedge
    );

    // Free arms race freely because the duplicate costs nothing.
    let free_catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "free-glm",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "local",
                "llama-small",
                128_000,
                Some(price(0.0, 0.0)),
                caps(false, false, false),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 1), provider("local", true, 1)],
    };
    let free_body =
        with_stream(json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":100}));
    let decision = choose(
        &router,
        &TestLive::default(),
        &free_catalog,
        "free-fast",
        None,
        &free_body,
    )
    .expect("free hedge");
    assert!(decision.hedge.is_some());
}

#[test]
fn a_tool_loop_keeps_its_endpoint_and_logs_it() {
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "qwen-3-32b",
                128_000,
                Some(price(0.10, 0.20)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "deepseek",
                "deepseek-chat",
                256_000,
                Some(price(0.14, 0.28)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 1), provider("deepseek", true, 1)],
    };
    let mut improved = catalog.clone();
    improved.endpoints.push(endpoint(
        "cheap",
        "glm-4-flash",
        128_000,
        Some(price(0.01, 0.01)),
        caps(true, false, true),
        true,
    ));
    improved.providers.push(provider("cheap", true, 1));

    let router = standard_router();
    let live = TestLive::default();
    let body = with_tools(with_tool_history(tiny_body()));
    let mut endpoints = Vec::new();
    for turn in 0..3 {
        let pool = if turn == 0 { &catalog } else { &improved };
        let decision =
            choose(&router, &live, pool, "low", Some("agent-loop"), &body).expect("turn");
        endpoints.push(format!("{}/{}", decision.provider_id, decision.model_id));
        router.confirm_success(
            Some("agent-loop"),
            &decision.provider_id,
            &decision.model_id,
        );
    }
    assert_eq!(endpoints[0], endpoints[1]);
    assert_eq!(endpoints[1], endpoints[2]);

    let log = router.decisions(10);
    let logged = log
        .iter()
        .take(3)
        .map(|record| format!("{}/{}", record.provider_id, record.model_id))
        .collect::<Vec<_>>();
    assert!(
        logged.iter().all(|endpoint| endpoint == &endpoints[0]),
        "{logged:?}"
    );
}

#[test]
fn dropping_tools_is_refused_mid_tool_loop() {
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "gemma-7b",
                128_000,
                Some(price(0.05, 0.10)),
                caps(false, false, false),
                true,
            ),
            endpoint(
                "local",
                "llama-small",
                128_000,
                Some(price(0.0, 0.0)),
                caps(false, false, false),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 1), provider("local", true, 1)],
    };
    let router = standard_router();
    let live = TestLive::default();

    // Clean history: tools may be dropped, and the reason is recorded.
    let clean = choose(&router, &live, &catalog, "low", None, &tiny_body()).expect("clean");
    assert!(clean.degraded.contains(&"tools".to_owned()));

    // Tool history: dropping tools would corrupt the loop, so the request fails.
    let dirty = with_tool_history(tiny_body());
    let error = choose(&router, &live, &catalog, "low", None, &dirty)
        .expect_err("must not drop tools mid-loop");
    match error {
        RouteError::NoEligible { excluded, .. } => assert!(
            excluded
                .iter()
                .any(|entry| entry.reason.contains("tool calling")),
            "{excluded:?}"
        ),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn on_device_is_the_last_resort_when_an_apple_endpoint_exists() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "apple",
            "apple-3b",
            4_096,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        )],
        providers: vec![provider("apple", true, 1)],
    };
    let router = standard_router();
    let body = json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":64});
    let decision =
        choose(&router, &TestLive::default(), &catalog, "free", None, &body).expect("on-device");
    assert_eq!(decision.provider_id, "apple");
    assert_eq!(decision.model_id, "apple-3b");
    assert!(decision.degraded.contains(&"on-device".to_owned()));
    assert!(decision.header_value().contains("on-device"));
}

#[test]
fn a_tools_request_never_uses_the_on_device_apple_floor() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "apple",
            "apple-intelligence",
            3_800,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        )],
        providers: vec![provider("apple", true, 1)],
    };
    let router = standard_router();
    let body = with_tools(tiny_body());
    let error = choose(&router, &TestLive::default(), &catalog, "free", None, &body)
        .expect_err("tools must not reach apple");
    assert!(matches!(error, RouteError::NoEligible { .. }), "{error:?}");
}

#[test]
fn an_over_context_request_never_uses_the_on_device_apple_floor() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "apple",
            "apple-intelligence",
            3_800,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        )],
        providers: vec![provider("apple", true, 1)],
    };
    let router = standard_router();
    let body = json!({
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 4_096
    });
    let error = choose(&router, &TestLive::default(), &catalog, "free", None, &body)
        .expect_err("over-context must not reach apple");
    assert!(matches!(error, RouteError::NoEligible { .. }), "{error:?}");
}

#[test]
fn a_text_request_degrades_to_apple_after_the_remote_is_exhausted() {
    let mut catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "free-glm",
                128_000,
                Some(price(0.0, 0.0)),
                caps(false, false, false),
                true,
            ),
            endpoint(
                "apple",
                "apple-intelligence",
                3_800,
                Some(price(0.0, 0.0)),
                caps(false, false, false),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 1), provider("apple", true, 1)],
    };
    catalog.endpoints[1].provider_index = 1;
    let router = standard_router();
    let mut live = TestLive::default();
    live.exclusions.insert(
        ("acme".to_owned(), "free-glm".to_owned()),
        "quota exhausted until reset".to_owned(),
    );
    let body = json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":64});
    let decision = choose(&router, &live, &catalog, "free", None, &body).expect("apple floor");
    assert_eq!(decision.provider_id, "apple");
    assert!(decision.degraded.contains(&"on-device".to_owned()));
}

#[test]
fn apple_unavailable_falls_through_to_no_eligible() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "free-glm",
            128_000,
            Some(price(0.0, 0.0)),
            caps(false, false, false),
            true,
        )],
        providers: vec![provider("acme", true, 1), provider("apple", false, 0)],
    };
    let router = standard_router();
    let mut live = TestLive::default();
    live.exclusions.insert(
        ("acme".to_owned(), "free-glm".to_owned()),
        "quota exhausted until reset".to_owned(),
    );
    let body = json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":64});
    let error = choose(&router, &live, &catalog, "free", None, &body)
        .expect_err("unavailable apple must not fake the floor");
    match error {
        RouteError::NoEligible { excluded, .. } => assert!(
            excluded
                .iter()
                .any(|entry| entry.provider == "apple" && entry.reason.contains("unreachable")),
            "{excluded:?}"
        ),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn unproven_models_are_eligible_but_rank_below_proven_ones() {
    let mut catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "gpt-4o",
                128_000,
                Some(price(2.5, 10.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "claude-3-5-sonnet",
                128_000,
                Some(price(3.0, 15.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 2)],
    };
    catalog.endpoints[0].admission = AdmissionStatus::Passed;
    catalog.endpoints[1].admission = AdmissionStatus::Unproven("upstream rate-limited".to_owned());
    let router = standard_router();
    let live = TestLive::default();
    let decision =
        choose(&router, &live, &catalog, "best", None, &tiny_body()).expect("proven must win");
    assert_eq!(decision.model_id, "gpt-4o");
    assert!(!decision.why.contains(&"unproven".to_owned()));

    // A pool with only an unproven model still serves; it just says so.
    catalog.endpoints.remove(0);
    let decision =
        choose(&router, &live, &catalog, "best", None, &tiny_body()).expect("unproven is eligible");
    assert_eq!(decision.model_id, "claude-3-5-sonnet");
    assert!(decision.why.contains(&"unproven".to_owned()));
}

#[test]
fn a_fresh_catalog_with_no_evidence_routes_unproven() {
    let mut catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "gpt-4o",
            128_000,
            Some(price(2.5, 10.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    lanemux::catalog::apply_evidence(&mut catalog, &Evidence::default(), true);
    assert!(matches!(
        catalog.endpoints[0].admission,
        AdmissionStatus::Unproven(_)
    ));
    let router = standard_router();
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "best",
        None,
        &tiny_body(),
    )
    .expect("cold install must serve");
    assert_eq!(decision.model_id, "gpt-4o");
}

#[test]
fn unknown_family_warnings_are_once_per_family_and_skip_meta_routers() {
    let router = standard_router();
    router.warn_unknown_family("acme", "liquid/lfm-3-1.7b:free", None);
    router.warn_unknown_family("acme", "liquid/lfm-9b:free", None);
    assert_eq!(router.warned_family_count(), 1);
    router.warn_unknown_family("openrouter", "openrouter/auto", None);
    router.warn_unknown_family("openrouter", "openrouter/pareto-code", None);
    assert_eq!(router.warned_family_count(), 1);
}

#[test]
fn meta_routers_are_not_models() {
    assert!(lanemux::catalog::is_meta_router("openrouter", "auto"));
    assert!(lanemux::catalog::is_meta_router("openrouter", "free"));
    assert!(lanemux::catalog::is_meta_router(
        "openrouter",
        "pareto-fast"
    ));
    assert!(!lanemux::catalog::is_meta_router(
        "openrouter",
        "gemini-2-pro"
    ));
    assert!(!lanemux::catalog::is_meta_router("acme", "auto"));

    let catalog = Catalog {
        endpoints: vec![endpoint(
            "openrouter",
            "auto",
            128_000,
            Some(price(1.0, 1.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("openrouter", true, 1)],
    };
    let error = choose(
        &standard_router(),
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &tiny_body(),
    )
    .expect_err("meta-router must not be routed");
    match error {
        lanemux::router::RouteError::NoEligible { excluded, .. } => assert!(
            excluded
                .iter()
                .any(|entry| entry.reason.contains("meta-router")),
            "{excluded:?}"
        ),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn a_session_pin_holds_across_turns_and_expires_with_the_ttl() {
    let clock = Arc::new(ManualClock::new(NOW));
    let router = make_router(modes(), QualityTable::default(), clock.clone());
    let live = TestLive::default();
    let first = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "gpt-4o",
                128_000,
                Some(price(2.5, 10.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "llama-3.3-70b",
                128_000,
                Some(price(0.59, 0.79)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 2)],
    };
    let mut better = first.clone();
    better.endpoints.push(endpoint(
        "acme",
        "claude-3-5-sonnet",
        200_000,
        Some(price(3.0, 15.0)),
        caps(true, false, true),
        true,
    ));

    let decision = choose(&router, &live, &first, "best", Some("s1"), &tiny_body()).expect("first");
    assert_eq!(decision.model_id, "gpt-4o");
    router.confirm_success(Some("s1"), &decision.provider_id, &decision.model_id);

    let pinned = choose(&router, &live, &better, "best", Some("s1"), &tiny_body()).expect("pinned");
    assert_eq!(pinned.model_id, "gpt-4o");
    assert!(pinned.why.contains(&"affinity".to_owned()));

    clock.advance_secs(31 * 60);
    let expired =
        choose(&router, &live, &better, "best", Some("s1"), &tiny_body()).expect("expired");
    assert_eq!(expired.model_id, "claude-3-5-sonnet");
    assert!(!expired.why.contains(&"affinity".to_owned()));
}

#[test]
fn objectives_match_the_documented_formulas() {
    // Two identical, free models whose only difference is learned health.
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "fast",
                "llama-3.3-70b",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "slow",
                "llama-3.3-70b",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("fast", true, 1), provider("slow", true, 1)],
    };
    let router = standard_router();
    let mut live = TestLive::default();
    live.headroom.insert("slow".to_owned(), 0.1);
    live.reliability
        .insert(("slow".to_owned(), "llama-3.3-70b".to_owned()), 0.5);
    live.latency
        .insert(("slow".to_owned(), "llama-3.3-70b".to_owned()), 0.2);

    let decision = choose(&router, &live, &catalog, "free", None, &tiny_body()).expect("quality");
    assert_eq!(decision.provider_id, "fast");
    // health = .4*1 + .3*1 + .3*1; quality .78.
    let expected = 0.55 * 0.78 + 0.35;
    assert!(
        (decision.score - expected).abs() < 1e-9,
        "{} vs {expected}",
        decision.score
    );

    let slow_only = Catalog {
        endpoints: vec![endpoint(
            "slow",
            "llama-3.3-70b",
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("slow", true, 1)],
    };
    let slow = choose(&router, &live, &slow_only, "free", None, &tiny_body()).expect("slow");
    assert!(decision.score > slow.score);

    // `value` uses sqrt(quality * cost_score).
    let value_mode = Mode {
        id: "value".to_owned(),
        label: "Value".to_owned(),
        max_price: PriceCeiling {
            input: 10.0,
            output: 10.0,
        },
        max_request_cost: Some(1.0),
        monthly_budget: 0.0,
        min_quality: 0.0,
        unknown_quality: lanemux::mode::UnknownQuality::Allow,
        objective: Objective::Value,
        on_budget_end: OnBudgetEnd::Fail,
    };
    let value_router = make_router(
        vec![value_mode],
        QualityTable::default(),
        Arc::new(ManualClock::new(NOW)),
    );
    let paid = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "qwen-3-32b",
                128_000,
                Some(price(0.10, 0.20)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "llama-3.3-70b",
                128_000,
                Some(price(0.59, 0.79)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 2)],
    };
    let decision = choose(
        &value_router,
        &TestLive::default(),
        &paid,
        "value",
        None,
        &tiny_body(),
    )
    .expect("value");
    assert!(
        decision.score > 0.0 && decision.score <= 1.0,
        "{}",
        decision.score
    );
    assert!(
        decision.why.contains(&"value".to_owned()) || decision.why.contains(&"cost".to_owned())
    );
}

#[test]
fn normalizer_detects_caps_and_computes_a_stable_session_key() {
    let router = standard_router();
    let body = with_tools(with_vision(with_json(json!({
        "messages": [
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "hello"}
        ],
        "stream": true
    }))));
    let request = router
        .request_with_session("free", None, None, &body)
        .expect("request");
    assert!(request.normalized.tools);
    assert!(request.normalized.vision);
    assert!(request.normalized.json_schema);
    assert!(request.normalized.stream);
    let key = request.normalized.session_key.clone().expect("hash key");
    assert_eq!(key.len(), 64);

    let again = router
        .request_with_session("free", None, None, &body)
        .expect("request");
    assert_eq!(again.normalized.session_key.as_deref(), Some(key.as_str()));

    let header = router
        .request_with_session("free", None, Some("client-session"), &body)
        .expect("request");
    assert_eq!(
        header.normalized.session_key.as_deref(),
        Some("client-session")
    );
}

#[test]
fn max_tokens_is_clamped_to_the_model_output_limit() {
    let catalog = Catalog {
        endpoints: vec![Endpoint {
            model: UpstreamModel {
                id: "claude-3-5-sonnet".to_owned(),
                family: None,
                context_length: Some(200_000),
                max_output_tokens: Some(256),
                text_output: true,
                pricing: Some(price(1.0, 2.0)),
                supported_parameters: Vec::new(),
                capabilities: caps(true, false, true),
            },
            ..endpoint(
                "acme",
                "claude-3-5-sonnet",
                200_000,
                Some(price(1.0, 2.0)),
                caps(true, false, true),
                true,
            )
        }],
        providers: vec![provider("acme", true, 1)],
    };
    let router = standard_router();
    let body = json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":4096});
    let decision =
        choose(&router, &TestLive::default(), &catalog, "best", None, &body).expect("clamped");
    assert_eq!(decision.max_tokens, 256);
    assert!(decision.worst_case > 0.0);
}

#[test]
fn routing_p99_stays_under_five_milliseconds_in_debug() {
    let mut endpoints = Vec::new();
    let prices = [0.0, 0.05, 0.1, 0.2, 0.59, 1.0, 2.5, 3.0];
    for provider_index in 0..10 {
        for model_index in 0..10 {
            let id = match model_index % 4 {
                0 => "llama-3.3-70b",
                1 => "qwen-3-32b",
                2 => "mistral-small",
                _ => "deepseek-chat",
            };
            let mut endpoint = endpoint(
                &format!("p{provider_index}"),
                &format!("{id}-{provider_index}-{model_index}"),
                200_000,
                Some(price(
                    prices[model_index % prices.len()],
                    prices[(model_index + 1) % prices.len()],
                )),
                caps(true, true, true),
                true,
            );
            endpoint.provider_index = provider_index;
            endpoints.push(endpoint);
        }
    }
    let catalog = Catalog {
        endpoints,
        providers: (0..10)
            .map(|index| provider(&format!("p{index}"), true, 10))
            .collect(),
    };
    let router = standard_router();
    let live = TestLive::default();

    for _ in 0..100 {
        let _ = choose(&router, &live, &catalog, "low", None, &tiny_body());
    }

    let iterations = 10_000;
    let mut timings = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let request = router
            .request_with_session("low", None, None, &tiny_body())
            .expect("request");
        let _ = router.choose_with(&request, &catalog, &live);
        timings.push(started.elapsed().as_nanos() as u64);
    }
    timings.sort_unstable();
    let p99 = timings[(iterations * 99 / 100).min(iterations - 1)];
    println!("routing p99: {:.3} ms", p99 as f64 / 1_000_000.0);
    assert!(p99 < 5_000_000, "routing p99 {} ns exceeds 5 ms", p99);
}

#[test]
fn class_suffixes_bias_the_ordering_without_emptying_the_pool() {
    use std::collections::HashMap as Map;

    let quality = QualityTable::from_config(&Map::from([
        ("alpha".to_owned(), 0.98),
        ("beta".to_owned(), 1.0),
        ("gamma".to_owned(), 0.70),
    ]));
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "alpha-model",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "beta-reasoning-model",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "gamma-fast-model",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 3)],
    };
    let mut live = TestLive::default();
    live.reliability
        .insert(("acme".to_owned(), "beta-reasoning-model".to_owned()), 0.9);
    live.latency
        .insert(("acme".to_owned(), "alpha-model".to_owned()), 0.0);
    live.latency
        .insert(("acme".to_owned(), "beta-reasoning-model".to_owned()), 0.0);
    live.latency
        .insert(("acme".to_owned(), "gamma-fast-model".to_owned()), 1.0);

    let router = make_router(vec![Mode::free()], quality, Arc::new(ManualClock::new(NOW)));
    let auto = choose(&router, &live, &catalog, "free", None, &tiny_body()).expect("auto");
    let fast = choose(&router, &live, &catalog, "free-fast", None, &tiny_body()).expect("fast");
    let smart = choose(&router, &live, &catalog, "free-smart", None, &tiny_body()).expect("smart");

    assert_eq!(auto.model_id, "alpha-model");
    assert_eq!(fast.model_id, "gamma-fast-model");
    assert_eq!(smart.model_id, "beta-reasoning-model");
    assert!(
        fast.why.contains(&"class-fast".to_owned()),
        "class must be visible: {:?}",
        fast.why
    );
    assert!(
        fast.header_value().contains("class-fast"),
        "{}",
        fast.header_value()
    );

    // A bias is not a filter: when only the reasoning model is available, a
    // `-fast` request still gets an answer.
    let reasoning_only = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "beta-reasoning-model",
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let decision = choose(
        &router,
        &live,
        &reasoning_only,
        "free-fast",
        None,
        &tiny_body(),
    )
    .expect("fast still answers with only a reasoning model");
    assert_eq!(decision.model_id, "beta-reasoning-model");
}

#[test]
fn the_removed_caveman_ids_are_unknown_modes_not_unknown_models() {
    let router = standard_router();
    for model in ["caveman", "caveman-fast", "caveman-long"] {
        let error = router
            .request(model, None, &tiny_body())
            .expect_err("caveman ids are gone");
        match error {
            lanemux::router::RouteError::UnknownMode { name, available } => {
                assert_eq!(name, model);
                assert!(available.contains("free"), "{available}");
            }
            other => panic!("expected UnknownMode for {model}, got {other:?}"),
        }
    }
}

// ---- M11: scoring discrimination, scarcity and numeric routing ----------

fn scored(model: &str, quality: QualityTable) -> Decision {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            model,
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let router = make_router(vec![Mode::free()], quality, Arc::new(ManualClock::new(NOW)));
    choose(
        &router,
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &tiny_body(),
    )
    .expect("score")
}

#[test]
fn five_same_family_models_earn_five_distinct_scores() {
    let models = [
        "gpt-4.1",
        "gpt-4o",
        "gpt-4o-2025-04-14",
        "gpt-4o-2024-05-13",
        "gpt-search-a",
    ];
    let mut scores = Vec::new();
    for model in models {
        let decision = scored(model, QualityTable::default());
        scores.push((model, decision.score, decision.breakdown.clone()));
    }
    for left in 0..scores.len() {
        for right in left + 1..scores.len() {
            assert!(
                (scores[left].1 - scores[right].1).abs() > 1e-6,
                "{} and {} collapsed to {}",
                scores[left].0,
                scores[right].0,
                scores[left].1
            );
        }
    }
    let ordered = scores
        .iter()
        .map(|(model, _, _)| *model)
        .collect::<Vec<_>>();
    assert_eq!(
        ordered,
        vec![
            "gpt-4.1",
            "gpt-4o",
            "gpt-4o-2025-04-14",
            "gpt-4o-2024-05-13",
            "gpt-search-a",
        ]
    );
    assert!(scores[0].2.quality > scores[1].2.quality);
    assert!(scores[1].2.quality > scores[2].2.quality);
    assert!(scores[2].2.quality > scores[3].2.quality);
    assert_eq!(scores[4].2.role.as_deref(), Some("search"));
}

#[test]
fn a_dated_snapshot_ranks_below_an_undated_alias_and_newer_snapshot() {
    let undated = scored("gpt-4o", QualityTable::default());
    let newer = scored("gpt-4o-2025-04-14", QualityTable::default());
    let older = scored("gpt-4o-2024-05-13", QualityTable::default());
    assert!(undated.score > newer.score, "{undated:?}");
    assert!(newer.score > older.score, "{newer:?}");
    assert_eq!(undated.breakdown.quality_recency, 1.0);
    assert!(older.breakdown.quality_recency < newer.breakdown.quality_recency);
}

#[test]
fn scarcity_makes_a_monthly_pool_lose_but_a_hard_request_can_still_spend_it() {
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "metered",
                "gpt-4o",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "free",
                "gpt-4o",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("metered", true, 1), provider("free", true, 1)],
    };
    let router = make_router(
        vec![Mode::free()],
        QualityTable::default(),
        Arc::new(ManualClock::new(NOW)),
    );
    let mut live = TestLive::default();
    live.scarcity.insert("metered".to_owned(), 0.03);
    let decision = choose(&router, &live, &catalog, "free", None, &tiny_body()).expect("equal");
    assert_eq!(decision.provider_id, "free", "{decision:?}");
    assert!(decision.why.contains(&"scarcity".to_owned()) || decision.breakdown.scarcity < 1.0);

    // A nearly-empty pool is unattractive, not forbidden: a genuinely hard
    // numeric request can still spend the good quota, and says so.
    let hard = Catalog {
        endpoints: vec![
            endpoint(
                "metered",
                "gpt-4.1",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "free",
                "gemma-7b",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("metered", true, 1), provider("free", true, 1)],
    };
    let decision = choose(&router, &live, &hard, "free", None, &numeric_body()).expect("hard");
    assert_eq!(decision.provider_id, "metered", "{decision:?}");
    assert!(decision.why.contains(&"scarcity-escape".to_owned()));
}

fn numeric_body() -> Value {
    json!({"messages": [{"role": "user", "content": "Compare the cost per contact: 12 USD per 100 contacts versus 15 USD per 90 contacts. Which is cheaper? 12*100 = 1200 and 15*90 = 1350."}]})
}

#[test]
fn the_numeric_heuristic_prefers_a_reasoning_model_and_excludes_search() {
    let mut models = HashMap::new();
    models.insert("gpt-search-a".to_owned(), 0.99);
    models.insert("deepseek-reasoner".to_owned(), 0.70);
    let quality = QualityTable::from_config_with_models(&HashMap::new(), &models);
    let catalog = Catalog {
        endpoints: vec![
            endpoint(
                "acme",
                "gpt-search-a",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "acme",
                "deepseek-reasoner",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("acme", true, 2)],
    };
    let router = make_router(vec![Mode::free()], quality, Arc::new(ManualClock::new(NOW)));
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &numeric_body(),
    )
    .expect("numeric");
    assert_eq!(decision.model_id, "deepseek-reasoner", "{decision:?}");
    assert!(decision.why.contains(&"numeric-heuristic".to_owned()));
    assert!(!decision.why.contains(&"fallback".to_owned()));
}

#[test]
fn the_numeric_heuristic_falls_back_when_no_better_model_is_eligible() {
    let mut models = HashMap::new();
    models.insert("gpt-search-a".to_owned(), 0.99);
    let quality = QualityTable::from_config_with_models(&HashMap::new(), &models);
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "gpt-search-a",
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let router = make_router(vec![Mode::free()], quality, Arc::new(ManualClock::new(NOW)));
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &numeric_body(),
    )
    .expect("fallback");
    assert_eq!(decision.model_id, "gpt-search-a");
    assert!(decision.why.contains(&"numeric-heuristic".to_owned()));
    assert!(decision.why.contains(&"fallback".to_owned()));
}

// ---- M12: reachable low, calibrated scarcity and honest numerics ----------

#[test]
fn an_unknown_quality_model_is_eligible_in_low_but_strict_excludes_it() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "mystery-model",
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let clock = Arc::new(ManualClock::new(NOW));

    // Default policy: unknown quality is eligible in `low`.
    let router = make_router(modes(), QualityTable::default(), clock.clone());
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "low",
        None,
        &tiny_body(),
    )
    .expect("unknown quality is eligible under allow");
    assert_eq!(decision.model_id, "mystery-model");
    assert!(!decision.breakdown.quality_known);
    assert!(decision.breakdown.quality_confidence < 1.0);

    // Strict restores the pre-M12 exclusion.
    let mut strict = Mode::low();
    strict.unknown_quality = lanemux::mode::UnknownQuality::Strict;
    let router = make_router(
        vec![Mode::free(), strict.clone(), Mode::best()],
        QualityTable::default(),
        clock,
    );
    let error = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "low",
        None,
        &tiny_body(),
    )
    .expect_err("strict excludes unknown quality");
    match error {
        RouteError::NoEligible { excluded, .. } => assert!(
            excluded
                .iter()
                .any(|entry| entry.reason.contains("unknown_quality = strict")),
            "{excluded:?}"
        ),
        other => panic!("unexpected error: {other:?}"),
    }

    // A curated family still routes under strict: only unknown evidence is out.
    let known = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "glm-4-flash",
            128_000,
            Some(price(0.01, 0.01)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let decision = choose(
        &router,
        &TestLive::default(),
        &known,
        "low",
        None,
        &tiny_body(),
    )
    .expect("known quality survives strict");
    assert_eq!(decision.model_id, "glm-4-flash");
}

#[test]
fn scarcity_loses_a_close_pool_at_55_percent_and_yields_at_95_percent() {
    let mut models = HashMap::new();
    models.insert("mid-model".to_owned(), 0.86);
    let quality = QualityTable::from_config_with_models(&HashMap::new(), &models);
    let clock = Arc::new(ManualClock::new(NOW));

    let close = Catalog {
        endpoints: vec![
            endpoint(
                "metered",
                "gpt-4o",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "free",
                "gpt-4o",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("metered", true, 1), provider("free", true, 1)],
    };
    let router = make_router(modes(), quality.clone(), clock.clone());

    // 55% remaining in a monthly pool is 0.33 in the state's term.
    let mut live = TestLive::default();
    live.scarcity.insert("metered".to_owned(), 0.33);
    let decision = choose(&router, &live, &close, "low", None, &tiny_body()).expect("55%");
    assert_eq!(decision.provider_id, "free", "{decision:?}");
    assert!(decision.why.contains(&"scarcity".to_owned()));

    // 95% remaining is 0.57; the better model can still win on quality.
    let strong = Catalog {
        endpoints: vec![
            endpoint(
                "metered",
                "gpt-4.1",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "free",
                "qwen-3-32b",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("metered", true, 1), provider("free", true, 1)],
    };
    let mut live = TestLive::default();
    live.scarcity.insert("metered".to_owned(), 0.57);
    let decision = choose(&router, &live, &strong, "low", None, &tiny_body()).expect("95%");
    assert_eq!(decision.provider_id, "metered", "{decision:?}");

    // At 30% even one quality band lower wins.
    let band = Catalog {
        endpoints: vec![
            endpoint(
                "metered",
                "gpt-4.1",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
            endpoint(
                "free",
                "mid-model",
                128_000,
                Some(price(0.0, 0.0)),
                caps(true, false, true),
                true,
            ),
        ],
        providers: vec![provider("metered", true, 1), provider("free", true, 1)],
    };
    let mut live = TestLive::default();
    live.scarcity.insert("metered".to_owned(), 0.18);
    let decision = choose(&router, &live, &band, "low", None, &tiny_body()).expect("30%");
    assert_eq!(decision.provider_id, "free", "{decision:?}");

    // A hard numeric request keeps the escape hatch and says so.
    let mut live = TestLive::default();
    live.scarcity.insert("metered".to_owned(), 0.18);
    let decision = choose(&router, &live, &strong, "low", None, &numeric_body()).expect("hard");
    assert_eq!(decision.provider_id, "metered", "{decision:?}");
    assert!(decision.why.contains(&"scarcity-escape".to_owned()));
}

#[test]
fn a_numeric_request_served_without_a_reasoning_model_is_flagged() {
    let catalog = Catalog {
        endpoints: vec![endpoint(
            "acme",
            "plain-chat",
            128_000,
            Some(price(0.0, 0.0)),
            caps(true, false, true),
            true,
        )],
        providers: vec![provider("acme", true, 1)],
    };
    let router = make_router(
        vec![Mode::free()],
        QualityTable::default(),
        Arc::new(ManualClock::new(NOW)),
    );
    let decision = choose(
        &router,
        &TestLive::default(),
        &catalog,
        "free",
        None,
        &numeric_body(),
    )
    .expect("numeric fallback");
    assert_eq!(
        decision.warning.as_deref(),
        Some("arithmetic-request-served-by-non-reasoning-model")
    );
    assert!(decision.why.contains(&"numeric-heuristic".to_owned()));
    assert!(decision.why.contains(&"no-reasoning-capable".to_owned()));
    assert!(decision.why.contains(&"fallback".to_owned()));
}

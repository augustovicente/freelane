//! M2 routing: resolve a model id to a mode + class, then pick the first
//! endpoint that satisfies the mode's cost ceilings, the class's caps and the
//! live state (breaker, quota, budget).
//!
//! Scoring, quality floors, stickiness and hedging are M3.

use serde_json::Value;

use crate::catalog::{Catalog, Endpoint};
use crate::mode::{Class, Mode, Requirements};
use crate::pricing::ResolvedPrice;

/// Used when the request does not declare `max_tokens`. A provider's default
/// completion length is unbounded, so cost admission needs a conservative
/// number rather than zero.
pub const DEFAULT_MAX_TOKENS: u64 = 4_096;

#[derive(Debug, Clone, Copy, Default)]
pub struct RequestEstimate {
    pub input_tokens: u64,
    pub max_tokens: u64,
}

impl RequestEstimate {
    pub fn from_body(body: &Value) -> Self {
        // Cheap and intentionally upward-biased. M3 calibrates this per
        // provider family from reported usage.
        let characters = serde_json::to_string(body)
            .map(|text| text.chars().count())
            .unwrap_or(0) as f64;
        let input_tokens = ((characters / 3.6) * 1.10).ceil() as u64;

        let max_tokens = ["max_tokens", "max_completion_tokens"]
            .iter()
            .find_map(|field| body.get(*field).and_then(as_u64))
            .unwrap_or(DEFAULT_MAX_TOKENS);

        Self {
            input_tokens,
            max_tokens,
        }
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
}

#[derive(Debug, Clone)]
pub enum RouteTarget {
    Mode { mode: String, class: Class },
    Pinned { provider: String, model: String },
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub raw_model: String,
    pub target: RouteTarget,
    pub estimate: RequestEstimate,
}

impl RouteRequest {
    pub fn is_pinned(&self) -> bool {
        matches!(self.target, RouteTarget::Pinned { .. })
    }

    pub fn mode_id(&self) -> Option<&str> {
        match &self.target {
            RouteTarget::Mode { mode, .. } => Some(mode),
            RouteTarget::Pinned { .. } => None,
        }
    }

    pub fn class(&self) -> Option<Class> {
        match &self.target {
            RouteTarget::Mode { class, .. } => Some(*class),
            RouteTarget::Pinned { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub provider_id: String,
    pub model_id: String,
    /// Reserved for M3 scoring; M2 always uses 0.0.
    pub score: f64,
    /// `None` for an explicit `<provider>/<model>` pin.
    pub mode: Option<String>,
    pub why: Vec<String>,
    /// The price in force at dispatch. Spend is charged from this snapshot,
    /// never from the catalog's current price.
    pub price: Option<ResolvedPrice>,
    /// Worst-case cost used for admission.
    pub worst_case: f64,
}

impl Decision {
    pub fn header_value(&self) -> String {
        format!(
            "{}/{} mode={} why={}",
            self.provider_id,
            self.model_id,
            self.mode.as_deref().unwrap_or("pin"),
            self.why.join(",")
        )
    }
}

#[derive(Debug, Clone)]
pub struct Excluded {
    pub provider: String,
    pub model: Option<String>,
    pub reason: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error(
        "unknown model `{0}`; use `auto`, a mode id, `<mode>-<class>`, or `<provider>/<model>`"
    )]
    UnknownModel(String),

    #[error("unknown mode `{name}`; available modes: {available}")]
    UnknownMode { name: String, available: String },

    #[error("no eligible model for `{model}` in mode `{mode}`")]
    NoEligible {
        model: String,
        mode: String,
        excluded: Vec<Excluded>,
    },
}

/// Live admission state (breaker, quota, budget). M1's static filters are
/// extended by this, not replaced: capability and price checks still run.
pub trait AdmissionState {
    fn exclusion(
        &self,
        provider: &str,
        model: &str,
        mode: Option<&Mode>,
        worst_case: f64,
    ) -> Option<String>;
}

/// The stateless view used by unit tests and by requests with no runtime.
pub struct OpenState;

impl AdmissionState for OpenState {
    fn exclusion(
        &self,
        _provider: &str,
        _model: &str,
        _mode: Option<&Mode>,
        _worst_case: f64,
    ) -> Option<String> {
        None
    }
}

pub struct Router {
    modes: Vec<Mode>,
    default_mode: String,
}

impl Router {
    pub fn new(modes: Vec<Mode>, default_mode: String) -> Self {
        Self {
            modes,
            default_mode,
        }
    }

    pub fn modes(&self) -> &[Mode] {
        &self.modes
    }

    pub fn default_mode(&self) -> &str {
        &self.default_mode
    }

    pub fn mode(&self, id: &str) -> Option<&Mode> {
        self.modes.iter().find(|mode| mode.id == id)
    }

    /// Resolve the public model id plus an optional `X-Lanemux-Mode` override.
    pub fn request(
        &self,
        model: &str,
        header_mode: Option<&str>,
        body: &Value,
    ) -> Result<RouteRequest, RouteError> {
        let raw = model.trim();
        if raw.is_empty() {
            return Err(RouteError::UnknownModel(model.to_owned()));
        }

        // Orca sends the provider-prefixed form; direct clients send the bare
        // id. Both address the same gateway model.
        let normalized = raw.strip_prefix("lanemux/").unwrap_or(raw);

        if let Some((provider, model_id)) = normalized.split_once('/') {
            if !provider.is_empty() && !model_id.is_empty() {
                return Ok(RouteRequest {
                    raw_model: raw.to_owned(),
                    target: RouteTarget::Pinned {
                        provider: provider.to_owned(),
                        model: model_id.to_owned(),
                    },
                    estimate: RequestEstimate::from_body(body),
                });
            }
        }

        let header_mode = header_mode
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .map(|mode| self.resolve_mode_name(mode))
            .transpose()?;

        // Exact mode ids win over the `<mode>-<class>` derivation, so a mode
        // literally called `client-fast` remains addressable.
        let (mode, class) = if normalized == "auto" {
            (
                header_mode.unwrap_or_else(|| self.default_mode.clone()),
                Class::Auto,
            )
        } else if self.mode(normalized).is_some() {
            (
                header_mode.unwrap_or_else(|| normalized.to_owned()),
                Class::Auto,
            )
        } else if let Some((base, class)) = split_class(normalized) {
            let mode = if base == "auto" {
                self.default_mode.clone()
            } else {
                base.to_owned()
            };
            if self.mode(&mode).is_none() {
                return Err(RouteError::UnknownModel(raw.to_owned()));
            }
            (header_mode.unwrap_or(mode), class)
        } else {
            return Err(RouteError::UnknownModel(raw.to_owned()));
        };

        if self.mode(&mode).is_none() {
            return Err(RouteError::UnknownMode {
                name: mode,
                available: self.available_modes(),
            });
        }

        Ok(RouteRequest {
            raw_model: raw.to_owned(),
            target: RouteTarget::Mode { mode, class },
            estimate: RequestEstimate::from_body(body),
        })
    }

    fn resolve_mode_name(&self, name: &str) -> Result<String, RouteError> {
        if name == "auto" {
            return Ok(self.default_mode.clone());
        }
        match self.mode(name) {
            Some(mode) => Ok(mode.id.clone()),
            None => Err(RouteError::UnknownMode {
                name: name.to_owned(),
                available: self.available_modes(),
            }),
        }
    }

    fn available_modes(&self) -> String {
        self.modes
            .iter()
            .map(|mode| mode.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The M3 seam. M2 returns the first endpoint that is eligible against the
    /// static catalog and the live state.
    pub fn choose(
        &self,
        request: &RouteRequest,
        catalog: &Catalog,
    ) -> Result<Decision, RouteError> {
        self.choose_with(request, catalog, &OpenState)
    }

    pub fn choose_with(
        &self,
        request: &RouteRequest,
        catalog: &Catalog,
        live: &dyn AdmissionState,
    ) -> Result<Decision, RouteError> {
        let mut excluded = Vec::new();
        let mut selected: Option<Candidate> = None;

        let (mode, requirements) = match &request.target {
            RouteTarget::Mode { mode, class } => {
                let mode = self.mode(mode).ok_or_else(|| RouteError::UnknownMode {
                    name: mode.clone(),
                    available: self.available_modes(),
                })?;
                (Some(mode), class.requirements())
            }
            RouteTarget::Pinned { provider, model } => {
                if catalog.provider(provider).is_none() {
                    return Err(RouteError::UnknownModel(request.raw_model.clone()));
                }

                // A pin is for debugging, so it bypasses modes and ceilings.
                selected = Some(match catalog.endpoint(provider, model) {
                    Some(endpoint) => {
                        Candidate::from_endpoint(endpoint, None, requirements_for_pin(), 0.0)
                    }
                    None => Candidate {
                        provider_id: provider.clone(),
                        model_id: model.clone(),
                        mode: None,
                        why: vec!["pinned".to_owned()],
                        price: None,
                        worst_case: 0.0,
                    },
                });
                (None, requirements_for_pin())
            }
        };

        if let Some(mode) = mode {
            for endpoint in &catalog.endpoints {
                match self.eligible(mode, requirements, request.estimate, endpoint, live) {
                    Ok(()) => {
                        let worst_case = self
                            .price_eligible(mode, request.estimate, endpoint)
                            .map(|(_, worst_case)| worst_case)
                            .unwrap_or(0.0);
                        selected = Some(Candidate::from_endpoint(
                            endpoint,
                            Some(mode),
                            requirements,
                            worst_case,
                        ));
                        break;
                    }
                    Err(reason) => excluded.push(Excluded {
                        provider: endpoint.provider_id.clone(),
                        model: Some(endpoint.model.id.clone()),
                        reason,
                    }),
                }
            }

            // Every configured provider that contributed no endpoints gets a
            // provider-level line, so a 503 is never vague.
            for status in &catalog.providers {
                if status.reachable && status.model_count == 0 {
                    excluded.push(Excluded {
                        provider: status.id.clone(),
                        model: None,
                        reason: "provider exposed no models".to_owned(),
                    });
                } else if !status.reachable {
                    excluded.push(Excluded {
                        provider: status.id.clone(),
                        model: None,
                        reason: format!(
                            "unreachable: {}",
                            status.error.as_deref().unwrap_or("no detail")
                        ),
                    });
                }
            }
        }

        match selected {
            Some(candidate) => Ok(Decision {
                provider_id: candidate.provider_id,
                model_id: candidate.model_id,
                score: 0.0,
                mode: candidate.mode,
                why: candidate.why,
                price: candidate.price,
                worst_case: candidate.worst_case,
            }),
            None => Err(RouteError::NoEligible {
                model: request.raw_model.clone(),
                mode: request.mode_id().unwrap_or("pin").to_owned(),
                excluded,
            }),
        }
    }

    fn eligible(
        &self,
        mode: &Mode,
        requirements: Requirements,
        estimate: RequestEstimate,
        endpoint: &Endpoint,
        live: &dyn AdmissionState,
    ) -> Result<(), String> {
        let (_, worst_case) = self.price_eligible(mode, estimate, endpoint)?;

        if let Some(reason) = live.exclusion(
            &endpoint.provider_id,
            &endpoint.model.id,
            Some(mode),
            worst_case,
        ) {
            return Err(reason);
        }

        // TODO(M3): min_quality and the objective ranking. M2 enforces the
        // ceiling, the worst-case request cost and the mode budget.

        let capabilities = endpoint.model.capabilities;
        if requirements.tools && !capabilities.tools {
            return Err("missing required capability: tool calling".to_owned());
        }
        if requirements.vision && !capabilities.vision {
            return Err("missing required capability: image input".to_owned());
        }

        if let Some(minimum) = requirements.min_context {
            match endpoint.model.context_length {
                Some(context) if context >= minimum => {}
                Some(context) => {
                    return Err(format!("context {context} < required {minimum}"));
                }
                None => {
                    return Err(format!(
                        "context length unknown, required at least {minimum}"
                    ));
                }
            }
        }

        Ok(())
    }

    fn price_eligible(
        &self,
        mode: &Mode,
        estimate: RequestEstimate,
        endpoint: &Endpoint,
    ) -> Result<(Option<ResolvedPrice>, f64), String> {
        let Some(resolved) = endpoint.price else {
            if mode.max_request_cost.is_some() {
                return Err(format!(
                    "price unknown; mode `{}` has a finite max_request_cost",
                    mode.id
                ));
            }
            // Uncapped request cost still cannot pass a monthly budget when
            // the worst case is unbounded.
            return Ok((None, f64::INFINITY));
        };
        let price = resolved.pricing;

        if !mode.max_price.allows(price) {
            return Err(format!(
                "price ${:.4}/Mtok input, ${:.4}/Mtok output exceeds mode `{}` ceiling \
                 ${:.4}/${:.4}",
                price.input_per_mtok(),
                price.output_per_mtok(),
                mode.id,
                mode.max_price.input,
                mode.max_price.output
            ));
        }

        let worst_case = estimate.input_tokens as f64 * price.prompt
            + estimate.max_tokens as f64 * price.completion;
        if let Some(max_cost) = mode.max_request_cost {
            if worst_case > max_cost + f64::EPSILON {
                return Err(format!(
                    "worst-case request cost ${worst_case:.6} exceeds mode `{}` \
                     max_request_cost ${max_cost:.6}",
                    mode.id
                ));
            }
        }

        Ok((Some(resolved), worst_case))
    }
}

fn requirements_for_pin() -> Requirements {
    Requirements {
        tools: false,
        vision: false,
        min_context: None,
    }
}

fn split_class(model: &str) -> Option<(&str, Class)> {
    let (base, suffix) = model.rsplit_once('-')?;
    let class = Class::from_suffix(suffix)?;
    Some((base, class))
}

struct Candidate {
    provider_id: String,
    model_id: String,
    mode: Option<String>,
    why: Vec<String>,
    price: Option<ResolvedPrice>,
    worst_case: f64,
}

impl Candidate {
    fn from_endpoint(
        endpoint: &Endpoint,
        mode: Option<&Mode>,
        requirements: Requirements,
        worst_case: f64,
    ) -> Self {
        let mut why = Vec::new();
        if let Some(mode) = mode {
            why.push("first-eligible".to_owned());
            if mode.is_free() {
                why.push("free".to_owned());
            }
            why.push("price-ok".to_owned());
        } else {
            why.push("pinned".to_owned());
        }

        if requirements.tools {
            why.push("caps:tools".to_owned());
        }
        if requirements.vision {
            why.push("caps:vision".to_owned());
        }
        if let Some(minimum) = requirements.min_context {
            why.push(format!("ctx>={minimum}"));
        }

        Self {
            provider_id: endpoint.provider_id.clone(),
            model_id: endpoint.model.id.clone(),
            mode: mode.map(|mode| mode.id.clone()),
            why,
            price: endpoint.price,
            worst_case,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ProviderStatus;
    use crate::mode::{Objective, OnBudgetEnd, PriceCeiling};
    use crate::model::{Capabilities, Pricing, UpstreamModel};
    use crate::pricing::PriceSource;
    use crate::spec::FreeRule;
    use serde_json::json;

    fn tools() -> Capabilities {
        Capabilities {
            tools: true,
            vision: false,
            json_schema: false,
        }
    }

    fn zero_price() -> Pricing {
        Pricing {
            prompt: 0.0,
            completion: 0.0,
        }
    }

    fn make_catalog(models: Vec<(&str, Option<u64>, Option<Pricing>, Capabilities)>) -> Catalog {
        let mut endpoints = Vec::new();
        let mut free_count = 0;
        for (model_id, context_length, pricing, capabilities) in models {
            let free = pricing.is_some_and(|price| price.is_zero());
            if free {
                free_count += 1;
            }
            endpoints.push(Endpoint {
                provider_index: 0,
                provider_id: "acme".to_owned(),
                model: UpstreamModel {
                    id: model_id.to_owned(),
                    context_length,
                    pricing,
                    supported_parameters: Vec::new(),
                    capabilities,
                },
                free,
                price: pricing.map(|pricing| ResolvedPrice {
                    pricing,
                    source: PriceSource::Provider,
                }),
            });
        }
        Catalog {
            endpoints,
            providers: vec![ProviderStatus {
                id: "acme".to_owned(),
                base_url: "http://example.invalid/v1".to_owned(),
                reachable: true,
                model_count: free_count,
                free_count,
                error: None,
                free_rule: FreeRule::PricingZero,
            }],
        }
    }

    fn router() -> Router {
        Router::new(vec![Mode::free(), Mode::low()], "low".to_owned())
    }

    #[test]
    fn model_ids_are_derived_from_modes() {
        assert_eq!(
            Mode::free()
                .model_ids()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![
                "free",
                "free-fast",
                "free-smart",
                "free-long",
                "free-vision"
            ]
        );
    }

    #[test]
    fn resolves_auto_mode_class_and_header() {
        let router = router();

        let request = router.request("auto", None, &json!({})).expect("auto");
        match request.target {
            RouteTarget::Mode { mode, class } => {
                assert_eq!(mode, "low");
                assert_eq!(class, Class::Auto);
            }
            other => panic!("unexpected target: {other:?}"),
        }

        let request = router
            .request("free-smart", None, &json!({}))
            .expect("mode class");
        match request.target {
            RouteTarget::Mode { mode, class } => {
                assert_eq!(mode, "free");
                assert_eq!(class, Class::Smart);
            }
            other => panic!("unexpected target: {other:?}"),
        }

        let request = router
            .request("free-smart", Some("low"), &json!({}))
            .expect("header override");
        match request.target {
            RouteTarget::Mode { mode, class } => {
                assert_eq!(mode, "low");
                assert_eq!(class, Class::Smart);
            }
            other => panic!("unexpected target: {other:?}"),
        }

        let request = router
            .request("auto", Some("free"), &json!({}))
            .expect("auto override");
        assert!(matches!(
            request.target,
            RouteTarget::Mode { ref mode, class: Class::Auto } if mode == "free"
        ));

        let request = router
            .request("acme/model", Some("free"), &json!({}))
            .expect("pin");
        assert!(request.is_pinned());

        assert!(matches!(
            router.request("nonsense", None, &json!({})),
            Err(RouteError::UnknownModel(_))
        ));
        assert!(matches!(
            router.request("auto", Some("missing"), &json!({})),
            Err(RouteError::UnknownMode { .. })
        ));
    }

    #[test]
    fn free_mode_cannot_select_a_non_zero_price_model() {
        let catalog = make_catalog(vec![
            (
                "paid-model",
                Some(200_000),
                Some(Pricing {
                    prompt: 0.000001,
                    completion: 0.000002,
                }),
                tools(),
            ),
            ("free-model", Some(200_000), Some(zero_price()), tools()),
        ]);
        let router = router();
        let request = router
            .request(
                "free",
                None,
                &json!({"messages": [{"role": "user", "content": "hi"}]}),
            )
            .expect("free mode");
        let decision = router.choose(&request, &catalog).expect("eligible");
        assert_eq!(decision.model_id, "free-model");
        assert_eq!(decision.mode.as_deref(), Some("free"));

        let only_paid = make_catalog(vec![(
            "paid-model",
            Some(200_000),
            Some(Pricing {
                prompt: 0.000001,
                completion: 0.000002,
            }),
            tools(),
        )]);
        let error = router
            .choose(&request, &only_paid)
            .expect_err("paid model must be rejected");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(
                    excluded
                        .iter()
                        .any(|entry| entry.reason.contains("exceeds mode `free` ceiling"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn unknown_price_is_ineligible_for_a_capped_mode() {
        let catalog = make_catalog(vec![("mystery", Some(200_000), None, tools())]);
        let router = router();
        let request = router
            .request("free", None, &json!({"messages": []}))
            .expect("free mode");
        let error = router
            .choose(&request, &catalog)
            .expect_err("unknown price");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(
                    excluded
                        .iter()
                        .any(|entry| entry.reason.contains("price unknown"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn unknown_price_is_eligible_in_an_uncapped_mode() {
        let catalog = make_catalog(vec![("mystery", Some(200_000), None, tools())]);
        let mode = Mode {
            id: "best".to_owned(),
            label: "Best".to_owned(),
            max_price: PriceCeiling {
                input: 1_000.0,
                output: 1_000.0,
            },
            max_request_cost: None,
            monthly_budget: 0.0,
            min_quality: 0.0,
            objective: Objective::Quality,
            on_budget_end: OnBudgetEnd::Fail,
        };
        let router = Router::new(vec![mode], "best".to_owned());
        let request = router
            .request("best", None, &json!({"messages": []}))
            .expect("best mode");
        let decision = router
            .choose(&request, &catalog)
            .expect("an uncapped mode admits an unknown price");
        assert_eq!(decision.model_id, "mystery");
        assert!(decision.price.is_none());
    }

    #[test]
    fn max_request_cost_filters_a_known_price() {
        let mode = Mode {
            id: "capped".to_owned(),
            label: "Capped".to_owned(),
            max_price: PriceCeiling {
                input: 1.0,
                output: 1.0,
            },
            max_request_cost: Some(0.000001),
            monthly_budget: 1.0,
            min_quality: 0.0,
            objective: Objective::Cost,
            on_budget_end: OnBudgetEnd::Fail,
        };
        let router = Router::new(vec![mode], "capped".to_owned());
        let catalog = make_catalog(vec![(
            "pricey",
            Some(200_000),
            Some(Pricing {
                prompt: 0.0000001,
                completion: 0.0000001,
            }),
            tools(),
        )]);
        let body = json!({
            "messages": [{"role": "user", "content": "x".repeat(10_000)}],
            "max_tokens": 4096
        });
        let request = router.request("capped", None, &body).expect("capped");
        let error = router
            .choose(&request, &catalog)
            .expect_err("worst case exceeds cap");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(
                    excluded
                        .iter()
                        .any(|entry| entry.reason.contains("worst-case request cost"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn auto_class_requires_tools_and_context() {
        let catalog = make_catalog(vec![
            (
                "no-tools",
                Some(200_000),
                Some(zero_price()),
                Capabilities::default(),
            ),
            ("small", Some(4_096), Some(zero_price()), tools()),
            ("winner", Some(131_072), Some(zero_price()), tools()),
        ]);
        let router = router();
        let request = router
            .request("free", None, &json!({"messages": []}))
            .expect("free");
        let decision = router.choose(&request, &catalog).expect("eligible");
        assert_eq!(decision.model_id, "winner");
        assert!(decision.why.contains(&"caps:tools".to_owned()));
    }

    #[test]
    fn pinned_models_bypass_mode_ceilings() {
        let catalog = make_catalog(vec![(
            "paid",
            Some(200_000),
            Some(Pricing {
                prompt: 0.001,
                completion: 0.002,
            }),
            tools(),
        )]);
        let router = router();
        let request = router
            .request("acme/paid", None, &json!({"messages": []}))
            .expect("pin");
        let decision = router.choose(&request, &catalog).expect("pinned");
        assert_eq!(decision.model_id, "paid");
        assert_eq!(decision.mode, None);
        assert!(decision.why.contains(&"pinned".to_owned()));
    }

    #[test]
    fn no_eligible_lists_provider_level_failures() {
        let mut catalog = make_catalog(vec![]);
        catalog.providers.push(ProviderStatus {
            id: "dead".to_owned(),
            base_url: "http://dead.invalid/v1".to_owned(),
            reachable: false,
            model_count: 0,
            free_count: 0,
            error: Some("connection refused".to_owned()),
            free_rule: FreeRule::All,
        });
        let router = router();
        let request = router
            .request("free", None, &json!({"messages": []}))
            .expect("free");
        let error = router.choose(&request, &catalog).expect_err("none");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(excluded.iter().any(|entry| entry.provider == "dead"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn unknown_model_and_mode_errors_are_distinct() {
        let router = router();
        assert!(matches!(
            router.request("free-bogus", None, &json!({})),
            Err(RouteError::UnknownModel(_))
        ));
        assert!(matches!(
            router.request("auto", Some("bogus"), &json!({})),
            Err(RouteError::UnknownMode { .. })
        ));
    }
}

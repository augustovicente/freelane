//! M1 routing: pick the first eligible endpoint in a stable order.
//!
//! This is intentionally dumb. The `choose` seam, `Decision` shape and
//! eligibility filters are what M3 fills with scoring, stickiness and hedging.

use crate::catalog::{Catalog, Endpoint};
use crate::model::UpstreamModel;

pub const VIRTUAL_MODELS: &[VirtualModel] = &[
    VirtualModel {
        id: "auto",
        requirements: Requirements {
            tools: true,
            vision: false,
            min_context: Some(65_536),
        },
        only_provider: None,
    },
    VirtualModel {
        id: "auto-fast",
        requirements: Requirements {
            tools: false,
            vision: false,
            min_context: None,
        },
        only_provider: None,
    },
    VirtualModel {
        id: "auto-smart",
        requirements: Requirements {
            tools: true,
            vision: false,
            min_context: None,
        },
        only_provider: None,
    },
    VirtualModel {
        id: "auto-long",
        requirements: Requirements {
            tools: false,
            vision: false,
            min_context: Some(400_000),
        },
        only_provider: None,
    },
    VirtualModel {
        id: "auto-vision",
        requirements: Requirements {
            tools: false,
            vision: true,
            min_context: None,
        },
        only_provider: None,
    },
    VirtualModel {
        id: "apple",
        requirements: Requirements {
            tools: false,
            vision: false,
            min_context: None,
        },
        only_provider: Some("apple"),
    },
];

#[derive(Debug, Clone, Copy)]
pub struct Requirements {
    pub tools: bool,
    pub vision: bool,
    pub min_context: Option<u64>,
}

#[derive(Debug)]
pub struct VirtualModel {
    pub id: &'static str,
    pub requirements: Requirements,
    /// `apple` is pinned to the on-device provider, not a ranked pool member.
    pub only_provider: Option<&'static str>,
}

pub fn virtual_model(id: &str) -> Option<&'static VirtualModel> {
    VIRTUAL_MODELS.iter().find(|model| model.id == id)
}

#[derive(Debug, Clone)]
pub enum RouteTarget {
    Virtual(&'static VirtualModel),
    Pinned { provider: String, model: String },
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub raw_model: String,
    pub target: RouteTarget,
}

impl RouteRequest {
    pub fn parse(model: &str) -> Result<Self, RouteError> {
        let raw = model.trim();
        if raw.is_empty() {
            return Err(RouteError::UnknownModel(model.to_owned()));
        }

        // The README and Orca examples use `freelane/auto`; clients that strip
        // the provider prefix send `auto`. Both are the same virtual model.
        let normalized = raw.strip_prefix("freelane/").unwrap_or(raw);

        if let Some(virtual_model) = virtual_model(normalized) {
            return Ok(Self {
                raw_model: raw.to_owned(),
                target: RouteTarget::Virtual(virtual_model),
            });
        }

        if let Some((provider, model_id)) = normalized.split_once('/') {
            if !provider.is_empty() && !model_id.is_empty() {
                return Ok(Self {
                    raw_model: raw.to_owned(),
                    target: RouteTarget::Pinned {
                        provider: provider.to_owned(),
                        model: model_id.to_owned(),
                    },
                });
            }
        }

        Err(RouteError::UnknownModel(raw.to_owned()))
    }

    pub fn requirements(&self) -> Requirements {
        match &self.target {
            RouteTarget::Virtual(model) => model.requirements,
            RouteTarget::Pinned { .. } => Requirements {
                tools: false,
                vision: false,
                min_context: None,
            },
        }
    }

    pub fn is_pinned(&self) -> bool {
        matches!(self.target, RouteTarget::Pinned { .. })
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub provider_id: String,
    pub model_id: String,
    /// Reserved for M3 scoring; M1 always uses 0.0.
    pub score: f64,
    pub why: Vec<String>,
}

impl Decision {
    pub fn header_value(&self) -> String {
        format!(
            "{}/{} why={}",
            self.provider_id,
            self.model_id,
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
    #[error("unknown model `{0}`; use a virtual model id or `<provider>/<model>`")]
    UnknownModel(String),

    #[error("no eligible free model for `{model}`")]
    NoEligible {
        model: String,
        excluded: Vec<Excluded>,
    },
}

pub struct Router {
    max_cost: f64,
}

impl Router {
    pub fn new(max_cost: f64) -> Self {
        Self { max_cost }
    }

    pub fn max_cost(&self) -> f64 {
        self.max_cost
    }

    /// The M3 seam. M1 returns the first eligible endpoint, ordered by config
    /// provider order and then model id.
    pub fn choose(
        &self,
        request: &RouteRequest,
        catalog: &Catalog,
    ) -> Result<Decision, RouteError> {
        let mut excluded = Vec::new();
        let mut selected: Option<Candidate> = None;

        match &request.target {
            RouteTarget::Pinned { provider, model } => {
                let status = match catalog.provider(provider) {
                    Some(status) => status,
                    None => {
                        return Err(RouteError::UnknownModel(request.raw_model.clone()));
                    }
                };

                if let Some(endpoint) = catalog.endpoint(provider, model) {
                    match self.eligible(request, endpoint) {
                        Ok(()) => {
                            selected = Some(Candidate::from_endpoint(endpoint, request));
                        }
                        Err(reason) => excluded.push(Excluded {
                            provider: provider.clone(),
                            model: Some(model.clone()),
                            reason,
                        }),
                    }
                } else {
                    // A pin is a debugging tool: if the catalog could not see
                    // the model (provider down), still try it when the free
                    // rule can decide without pricing metadata.
                    let placeholder = UpstreamModel::unknown(model);
                    if status.free_rule.is_free(&placeholder) {
                        selected = Some(Candidate {
                            provider_id: provider.clone(),
                            model_id: model.clone(),
                            why: vec!["pinned".to_owned(), "free".to_owned()],
                        });
                    } else {
                        excluded.push(Excluded {
                            provider: provider.clone(),
                            model: Some(model.clone()),
                            reason: format!(
                                "model not in catalog and {} cannot confirm it is free",
                                status.free_rule.describe()
                            ),
                        });
                    }
                }
            }
            RouteTarget::Virtual(virtual_model) => {
                if let Some(provider_id) = virtual_model.only_provider {
                    if catalog.provider(provider_id).is_none() {
                        excluded.push(Excluded {
                            provider: provider_id.to_owned(),
                            model: None,
                            reason: "provider is not configured".to_owned(),
                        });
                    }
                }

                for endpoint in &catalog.endpoints {
                    if let Some(provider_id) = virtual_model.only_provider {
                        if endpoint.provider_id != provider_id {
                            continue;
                        }
                    }

                    match self.eligible(request, endpoint) {
                        Ok(()) => {
                            selected = Some(Candidate::from_endpoint(endpoint, request));
                            break;
                        }
                        Err(reason) => excluded.push(Excluded {
                            provider: endpoint.provider_id.clone(),
                            model: Some(endpoint.model.id.clone()),
                            reason,
                        }),
                    }
                }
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

        match selected {
            Some(candidate) => Ok(Decision {
                provider_id: candidate.provider_id,
                model_id: candidate.model_id,
                score: 0.0,
                why: candidate.why,
            }),
            None => Err(RouteError::NoEligible {
                model: request.raw_model.clone(),
                excluded,
            }),
        }
    }

    fn eligible(&self, request: &RouteRequest, endpoint: &Endpoint) -> Result<(), String> {
        self.price_eligible(endpoint)?;

        if request.is_pinned() {
            return Ok(());
        }

        let requirements = request.requirements();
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

    fn price_eligible(&self, endpoint: &Endpoint) -> Result<(), String> {
        if endpoint.free {
            return Ok(());
        }
        if self.max_cost <= 0.0 {
            return Err("paid model; max_cost is 0.0".to_owned());
        }
        match endpoint.model.pricing {
            Some(price) if price.prompt <= self.max_cost && price.completion <= self.max_cost => {
                Ok(())
            }
            Some(price) => Err(format!(
                "price {}/{} per token exceeds max_cost {}",
                price.prompt, price.completion, self.max_cost
            )),
            None => Err("price unknown, cannot verify max_cost".to_owned()),
        }
    }
}

struct Candidate {
    provider_id: String,
    model_id: String,
    why: Vec<String>,
}

impl Candidate {
    fn from_endpoint(endpoint: &Endpoint, request: &RouteRequest) -> Self {
        let mut why = Vec::new();
        if request.is_pinned() {
            why.push("pinned".to_owned());
        } else {
            why.push("first-eligible".to_owned());
        }
        if endpoint.free {
            why.push("free".to_owned());
        } else {
            why.push("paid-opt-in".to_owned());
        }

        let requirements = request.requirements();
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
            why,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ProviderStatus;
    use crate::model::{Capabilities, Pricing};
    use crate::spec::FreeRule;

    fn catalog_with(models: Vec<(&str, &str, Option<u64>, bool, Capabilities)>) -> Catalog {
        let mut endpoints = Vec::new();
        let mut providers = Vec::new();
        for (index, (provider, model, context, free, capabilities)) in
            models.into_iter().enumerate()
        {
            if providers
                .iter()
                .all(|status: &ProviderStatus| status.id != provider)
            {
                providers.push(ProviderStatus {
                    id: provider.to_owned(),
                    base_url: "http://example.invalid/v1".to_owned(),
                    reachable: true,
                    model_count: 0,
                    free_count: 0,
                    error: None,
                    free_rule: FreeRule::All,
                });
            }
            endpoints.push(Endpoint {
                provider_index: index,
                provider_id: provider.to_owned(),
                model: UpstreamModel {
                    id: model.to_owned(),
                    context_length: context,
                    pricing: Some(Pricing {
                        prompt: 0.0,
                        completion: 0.0,
                    }),
                    supported_parameters: Vec::new(),
                    capabilities,
                },
                free,
            });
        }
        Catalog {
            endpoints,
            providers,
        }
    }

    #[test]
    fn virtual_ids_are_unchanged() {
        let ids = VIRTUAL_MODELS
            .iter()
            .map(|model| model.id)
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                "auto",
                "auto-fast",
                "auto-smart",
                "auto-long",
                "auto-vision",
                "apple"
            ]
        );
    }

    #[test]
    fn parse_accepts_virtual_ids_and_pins() {
        assert!(matches!(
            RouteRequest::parse("auto").expect("auto").target,
            RouteTarget::Virtual(_)
        ));
        assert!(matches!(
            RouteRequest::parse("freelane/auto")
                .expect("prefixed")
                .target,
            RouteTarget::Virtual(_)
        ));
        let pin = RouteRequest::parse("acme/model:free").expect("pin");
        assert!(matches!(pin.target, RouteTarget::Pinned { .. }));
        assert!(matches!(
            RouteRequest::parse("nonsense"),
            Err(RouteError::UnknownModel(_))
        ));
    }

    #[test]
    fn auto_requires_tools_and_context() {
        let tools = Capabilities {
            tools: true,
            vision: false,
            json_schema: false,
        };
        let catalog = catalog_with(vec![
            (
                "a",
                "no-tools",
                Some(200_000),
                true,
                Capabilities::default(),
            ),
            ("b", "small", Some(4_096), true, tools),
            ("c", "winner", Some(131_072), true, tools),
        ]);
        let router = Router::new(0.0);
        let request = RouteRequest::parse("auto").expect("auto");
        let decision = router.choose(&request, &catalog).expect("eligible");
        assert_eq!(decision.provider_id, "c");
        assert_eq!(decision.model_id, "winner");
        assert!(decision.why.contains(&"free".to_owned()));
        assert!(decision.why.contains(&"caps:tools".to_owned()));
    }

    #[test]
    fn max_cost_zero_excludes_paid_models() {
        let tools = Capabilities {
            tools: true,
            vision: false,
            json_schema: false,
        };
        let catalog = catalog_with(vec![("a", "paid", Some(200_000), false, tools)]);
        let router = Router::new(0.0);
        let request = RouteRequest::parse("auto").expect("auto");
        let error = router
            .choose(&request, &catalog)
            .expect_err("paid excluded");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(
                    excluded
                        .iter()
                        .any(|entry| entry.reason.contains("max_cost"))
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn pinned_models_skip_capability_checks() {
        let catalog = catalog_with(vec![("a", "plain", None, true, Capabilities::default())]);
        let router = Router::new(0.0);
        let request = RouteRequest::parse("a/plain").expect("pin");
        let decision = router.choose(&request, &catalog).expect("pinned");
        assert_eq!(decision.model_id, "plain");
        assert!(decision.why.contains(&"pinned".to_owned()));
    }

    #[test]
    fn no_eligible_lists_provider_level_failures() {
        let mut catalog = catalog_with(vec![]);
        catalog.providers.push(ProviderStatus {
            id: "dead".to_owned(),
            base_url: "http://dead.invalid/v1".to_owned(),
            reachable: false,
            model_count: 0,
            free_count: 0,
            error: Some("connection refused".to_owned()),
            free_rule: FreeRule::All,
        });
        let router = Router::new(0.0);
        let request = RouteRequest::parse("auto").expect("auto");
        let error = router.choose(&request, &catalog).expect_err("none");
        match error {
            RouteError::NoEligible { excluded, .. } => {
                assert!(excluded.iter().any(|entry| entry.provider == "dead"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}

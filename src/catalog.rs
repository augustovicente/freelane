//! The in-memory catalog built from each provider's `/models` endpoint.
//!
//! M1 discovers once at startup. M2 replaces this with a diffing sync loop;
//! the shape stays the same so routing does not have to change.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;

use crate::model::UpstreamModel;
use crate::provider::Provider;
use crate::spec::FreeRule;

#[derive(Debug, Clone)]
pub struct Endpoint {
    /// Index into `Catalog::providers`, preserving config order.
    pub provider_index: usize,
    pub provider_id: String,
    pub model: UpstreamModel,
    pub free: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderStatus {
    pub id: String,
    pub base_url: String,
    pub reachable: bool,
    pub model_count: usize,
    pub free_count: usize,
    pub error: Option<String>,
    pub free_rule: FreeRule,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub endpoints: Vec<Endpoint>,
    pub providers: Vec<ProviderStatus>,
}

impl Catalog {
    pub fn provider(&self, id: &str) -> Option<&ProviderStatus> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    pub fn endpoint(&self, provider_id: &str, model_id: &str) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.provider_id == provider_id && endpoint.model.id == model_id)
    }

    pub fn free_model_count(&self) -> usize {
        self.endpoints
            .iter()
            .filter(|endpoint| endpoint.free)
            .count()
    }
}

/// Ask every provider for its catalog concurrently. Failures are data, not
/// startup errors: a dead provider must not stop the gateway from serving.
pub async fn discover(providers: &[Arc<dyn Provider>], timeout: Duration) -> Catalog {
    let results = join_all(providers.iter().enumerate().map(|(index, provider)| {
        let id = provider.id().to_owned();
        let base_url = provider.spec().base_url.clone();
        let free_rule = provider.spec().free.clone();
        async move {
            let outcome = tokio::time::timeout(timeout, provider.list_models()).await;
            (index, id, base_url, free_rule, outcome)
        }
    }))
    .await;

    let mut catalog = Catalog::default();

    for (index, id, base_url, free_rule, outcome) in results {
        match outcome {
            Ok(Ok(mut models)) => {
                models.sort_by(|left, right| left.id.cmp(&right.id));
                let model_count = models.len();
                let free_count = models
                    .iter()
                    .filter(|model| free_rule.is_free(model))
                    .count();

                for model in models {
                    let free = free_rule.is_free(&model);
                    catalog.endpoints.push(Endpoint {
                        provider_index: index,
                        provider_id: id.clone(),
                        model,
                        free,
                    });
                }

                catalog.providers.push(ProviderStatus {
                    id,
                    base_url,
                    reachable: true,
                    model_count,
                    free_count,
                    error: None,
                    free_rule,
                });
            }
            Ok(Err(error)) => {
                catalog.providers.push(ProviderStatus {
                    id,
                    base_url,
                    reachable: false,
                    model_count: 0,
                    free_count: 0,
                    error: Some(error.to_string()),
                    free_rule,
                });
            }
            Err(_) => {
                catalog.providers.push(ProviderStatus {
                    id,
                    base_url,
                    reachable: false,
                    model_count: 0,
                    free_count: 0,
                    error: Some(format!(
                        "catalog request timed out after {}s",
                        timeout.as_secs()
                    )),
                    free_rule,
                });
            }
        }
    }

    // Stable order: config provider order, then model id.
    catalog.endpoints.sort_by(|left, right| {
        (left.provider_index, &left.model.id).cmp(&(right.provider_index, &right.model.id))
    });

    catalog
}

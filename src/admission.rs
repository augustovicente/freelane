//! Admission: four tiny probes per model version, stored as evidence, used by
//! eligibility instead of trusting declared capabilities.
//!
//! Probes are quota-aware and bounded. A model is routable only after `smoke`
//! passes; `tools` and `json` gate the matching request shapes, and `context`
//! catches an overstated window.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::catalog::{Catalog, Endpoint, ObservedCaps};
use crate::model::UpstreamModel;
use crate::provider::{ChatBody, ChatRequest, Provider};
use crate::sha256;
use crate::state::RuntimeState;
use crate::store::EvidenceRecord;

pub const TOOLS_PROBE: &str = "tools";
pub const JSON_PROBE: &str = "json";
pub const SMOKE_PROBE: &str = "smoke";
pub const CONTEXT_PROBE: &str = "context";
/// Below this advertised window the context probe is skipped.
pub const CONTEXT_PROBE_MIN: u64 = 32_768;
/// The context probe is capped at 32k prompt tokens: enough to catch a wildly
/// overstated window without spending a million tokens on a 1M model.
pub const CONTEXT_PROBE_MAX_TOKENS: u64 = 32_768;
/// A model's probes cost a handful of requests. Cap concurrent work at four.
pub const ADMISSION_CONCURRENCY: usize = 4;
/// Leave this fraction of the quota window untouched for real traffic.
pub const ADMISSION_MIN_HEADROOM: f64 = 0.25;
pub const DEFAULT_MAX_MODELS_PER_PROVIDER: usize = 64;

#[derive(Debug, Clone)]
pub struct Probe {
    pub passed: bool,
    pub detail: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ProbeSet {
    pub smoke: Option<Probe>,
    pub tools: Option<Probe>,
    pub json: Option<Probe>,
    pub context: Option<Probe>,
}

impl ProbeSet {
    pub fn smoke_passed(&self) -> bool {
        self.smoke.as_ref().is_some_and(|probe| probe.passed)
    }

    pub fn tools_passed(&self) -> bool {
        self.tools.as_ref().is_some_and(|probe| probe.passed)
    }

    pub fn json_passed(&self) -> bool {
        self.json.as_ref().is_some_and(|probe| probe.passed)
    }

    pub fn context_passed(&self) -> bool {
        self.context.as_ref().is_none_or(|probe| probe.passed)
    }

    pub fn observed(&self) -> ObservedCaps {
        ObservedCaps {
            smoke: self.smoke_passed(),
            tools: self.tools_passed(),
            json_schema: self.json_passed(),
            context: self.context_passed(),
        }
    }

    pub fn is_complete(&self, model: &UpstreamModel) -> bool {
        // Once smoke has a verdict the model version is admitted or excluded;
        // a failed smoke is not retried on every sync, only with `--all`.
        if self.smoke.is_none() {
            return false;
        }
        if !self.smoke_passed() {
            return true;
        }
        self.tools.is_some()
            && self.json.is_some()
            && (model.context_length.unwrap_or(0) < CONTEXT_PROBE_MIN || self.context.is_some())
    }

    fn records(&self, provider: &str, model: &str, version: &str) -> Vec<EvidenceRecord> {
        let mut records = Vec::new();
        for (name, probe) in [
            (SMOKE_PROBE, &self.smoke),
            (TOOLS_PROBE, &self.tools),
            (JSON_PROBE, &self.json),
            (CONTEXT_PROBE, &self.context),
        ] {
            if let Some(probe) = probe {
                records.push(EvidenceRecord {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                    version: version.to_owned(),
                    probe: name.to_owned(),
                    passed: probe.passed,
                    at: probe.at,
                    detail: probe.detail.clone(),
                });
            }
        }
        records
    }
}

/// All admission evidence, loaded once and kept in memory by the gateway.
#[derive(Debug, Default, Clone)]
pub struct Evidence {
    entries: HashMap<(String, String, String), ProbeSet>,
}

impl Evidence {
    pub fn from_records(records: Vec<EvidenceRecord>) -> Self {
        let mut evidence = Self::default();
        for record in records {
            let key = (record.provider, record.model, record.version);
            let probes = evidence.entries.entry(key).or_default();
            let probe = Probe {
                passed: record.passed,
                detail: record.detail,
                at: record.at,
            };
            match record.probe.as_str() {
                SMOKE_PROBE => probes.smoke = Some(probe),
                TOOLS_PROBE => probes.tools = Some(probe),
                JSON_PROBE => probes.json = Some(probe),
                CONTEXT_PROBE => probes.context = Some(probe),
                _ => {}
            }
        }
        evidence
    }

    pub fn get(&self, provider: &str, model: &str, version: &str) -> Option<&ProbeSet> {
        self.entries
            .get(&(provider.to_owned(), model.to_owned(), version.to_owned()))
    }

    pub fn insert(&mut self, provider: &str, model: &str, version: &str, probes: ProbeSet) {
        self.entries.insert(
            (provider.to_owned(), model.to_owned(), version.to_owned()),
            probes,
        );
    }

    pub fn is_complete(
        &self,
        provider: &str,
        model: &str,
        version: &str,
        upstream: &UpstreamModel,
    ) -> bool {
        self.get(provider, model, version)
            .is_some_and(|probes| probes.is_complete(upstream))
    }

    /// Distinct models probed for this provider since `since_ms`.
    pub fn models_probed_since(&self, provider: &str, since_ms: i64) -> usize {
        let mut models = HashSet::new();
        for ((row_provider, model, _), probes) in &self.entries {
            if row_provider != provider {
                continue;
            }
            let recent = [&probes.smoke, &probes.tools, &probes.json, &probes.context]
                .into_iter()
                .flatten()
                .any(|probe| probe.at >= since_ms);
            if recent {
                models.insert(model.clone());
            }
        }
        models.len()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct AdmissionOptions {
    /// Re-probe models that already have complete evidence.
    pub all: bool,
    /// Only free models (what `init` probes).
    pub free_only: bool,
    pub provider: Option<String>,
    pub dry_run: bool,
    pub run_context: bool,
    pub max_models_per_provider: usize,
}

impl Default for AdmissionOptions {
    fn default() -> Self {
        Self {
            all: false,
            free_only: false,
            provider: None,
            dry_run: false,
            run_context: true,
            max_models_per_provider: DEFAULT_MAX_MODELS_PER_PROVIDER,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdmissionOutcome {
    pub provider: String,
    pub model: String,
    pub version: String,
    pub probes: ProbeSet,
}

/// A stable fingerprint of the fields that change model behaviour. A price or
/// context change invalidates evidence automatically.
pub fn model_version(model: &UpstreamModel) -> String {
    let pricing = model
        .pricing
        .map(|pricing| {
            format!(
                "{:x}/{:x}",
                pricing.prompt.to_bits(),
                pricing.completion.to_bits()
            )
        })
        .unwrap_or_else(|| "none".to_owned());
    let capabilities = format!(
        "{}/{}/{}",
        model.capabilities.tools, model.capabilities.vision, model.capabilities.json_schema
    );
    let mut parameters = model.supported_parameters.clone();
    parameters.sort();
    let fingerprint = format!(
        "{}|{:?}|{:?}|{}|{}|{}|{}",
        model.id,
        model.context_length,
        model.max_output_tokens,
        model.text_output,
        pricing,
        capabilities,
        parameters.join(",")
    );
    sha256::hex_digest(fingerprint.as_bytes())
}

/// Run probes for a catalog. Existing complete evidence is skipped unless
/// `options.all`; models whose provider is out of headroom are skipped.
pub async fn run(
    providers: &[Arc<dyn Provider>],
    catalog: &Catalog,
    evidence: &Evidence,
    runtime: Option<&RuntimeState>,
    options: &AdmissionOptions,
) -> Vec<AdmissionOutcome> {
    let by_id = providers
        .iter()
        .map(|provider| (provider.id().to_owned(), provider.clone()))
        .collect::<HashMap<_, _>>();

    let mut seen = HashSet::new();
    let mut per_provider: HashMap<String, usize> = HashMap::new();
    let mut work = Vec::new();
    let now = runtime.map(RuntimeState::now_ms).unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    });
    let since = now - 3_600_000;

    for endpoint in &catalog.endpoints {
        if options.free_only && !endpoint.free {
            continue;
        }
        if let Some(provider) = &options.provider {
            if &endpoint.provider_id != provider {
                continue;
            }
        }
        if !seen.insert((endpoint.provider_id.clone(), endpoint.model.id.clone())) {
            continue;
        }
        if let Some(runtime) = runtime {
            if runtime.headroom(&endpoint.provider_id) < ADMISSION_MIN_HEADROOM {
                continue;
            }
        }
        if evidence.models_probed_since(&endpoint.provider_id, since)
            >= options.max_models_per_provider
        {
            continue;
        }
        let version = model_version(&endpoint.model);
        if !options.all
            && evidence.is_complete(
                &endpoint.provider_id,
                &endpoint.model.id,
                &version,
                &endpoint.model,
            )
        {
            continue;
        }
        let count = per_provider
            .entry(endpoint.provider_id.clone())
            .or_insert(0);
        if *count >= options.max_models_per_provider {
            continue;
        }
        *count += 1;
        let Some(provider) = by_id.get(&endpoint.provider_id).cloned() else {
            continue;
        };
        let endpoint = endpoint.clone();
        let run_context = options.run_context;
        work.push(async move {
            let probes = probe_endpoint(&provider, &endpoint, run_context).await;
            AdmissionOutcome {
                provider: endpoint.provider_id.clone(),
                model: endpoint.model.id.clone(),
                version,
                probes,
            }
        });
    }

    stream::iter(work)
        .buffer_unordered(ADMISSION_CONCURRENCY)
        .collect()
        .await
}

async fn probe_endpoint(
    provider: &Arc<dyn Provider>,
    endpoint: &Endpoint,
    run_context: bool,
) -> ProbeSet {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let mut probes = ProbeSet::default();

    let smoke = probe_smoke(provider, &endpoint.model.id).await;
    let smoke_passed = smoke.passed;
    probes.smoke = Some(probe(smoke, now));
    if !smoke_passed {
        return probes;
    }

    probes.tools = Some(probe(probe_tools(provider, &endpoint.model.id).await, now));
    probes.json = Some(probe(probe_json(provider, &endpoint.model.id).await, now));
    if run_context && endpoint.model.context_length.unwrap_or(0) >= CONTEXT_PROBE_MIN {
        probes.context = Some(probe(
            probe_context(provider, &endpoint.model.id, endpoint.model.context_length).await,
            now,
        ));
    }
    probes
}

fn probe(result: ProbeResult, at: i64) -> Probe {
    Probe {
        passed: result.passed,
        detail: result.detail,
        at,
    }
}

struct ProbeResult {
    passed: bool,
    detail: Option<String>,
}

fn passed(detail: Option<String>) -> ProbeResult {
    ProbeResult {
        passed: true,
        detail,
    }
}

fn failed(detail: impl Into<String>) -> ProbeResult {
    ProbeResult {
        passed: false,
        detail: Some(truncate(&detail.into(), 400)),
    }
}

async fn probe_smoke(provider: &Arc<dyn Provider>, model: &str) -> ProbeResult {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Reply with the single word: ready."}],
        "max_tokens": 16,
        "temperature": 0
    });
    match complete(provider, body).await {
        Ok(response) => {
            let message = message(&response);
            let content = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let tool_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty());
            if content.is_empty() && !tool_calls {
                failed("empty completion")
            } else {
                passed(None)
            }
        }
        Err(error) => failed(error),
    }
}

async fn probe_tools(provider: &Arc<dyn Provider>, model: &str) -> ProbeResult {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "What time is it? Call get_time."}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_time",
                "description": "Return the current time",
                "parameters": {
                    "type": "object",
                    "properties": {"timezone": {"type": "string"}},
                    "required": []
                }
            }
        }],
        "tool_choice": "auto",
        "max_tokens": 256,
        "temperature": 0
    });
    let response = match complete(provider, body).await {
        Ok(response) => response,
        Err(error) => return failed(error),
    };
    let calls = message(&response)
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if calls.is_empty() {
        return failed("no tool_calls in response");
    }
    for call in calls {
        let function = call.get("function");
        let name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.is_empty() {
            return failed("tool_call without a function name");
        }
        let arguments = function
            .and_then(|function| function.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        let arguments = match arguments {
            Value::String(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => value,
                Err(error) => return failed(format!("tool arguments are not JSON: {error}")),
            },
            value => value,
        };
        if !arguments.is_object() {
            return failed("tool arguments are not a JSON object");
        }
    }
    passed(Some(format!("{} tool_calls", 1)))
}

async fn probe_json(provider: &Arc<dyn Provider>, model: &str) -> ProbeResult {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Return {\"ok\": true} as JSON."}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "lanemux_probe",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {"ok": {"type": "boolean"}},
                    "required": ["ok"],
                    "additionalProperties": false
                }
            }
        },
        "max_tokens": 64,
        "temperature": 0
    });
    let response = match complete(provider, body).await {
        Ok(response) => response,
        Err(error) => return failed(error),
    };
    let content = message(&response)
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match serde_json::from_str::<Value>(content) {
        Ok(Value::Object(_)) | Ok(Value::Array(_)) => passed(None),
        Ok(_) => failed("response_format returned a scalar, not a JSON object"),
        Err(error) => failed(format!("response_format is not valid JSON: {error}")),
    }
}

async fn probe_context(
    provider: &Arc<dyn Provider>,
    model: &str,
    advertised: Option<u64>,
) -> ProbeResult {
    let tokens = advertised.unwrap_or(0).min(CONTEXT_PROBE_MAX_TOKENS);
    if tokens == 0 {
        return passed(Some("context probe not required".to_owned()));
    }
    let characters = (tokens as f64 * 3.0) as usize;
    let body = json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": format!("Reply with the single word: ok.\n{}", "x".repeat(characters))
        }],
        "max_tokens": 8,
        "temperature": 0
    });
    match complete(provider, body).await {
        Ok(response) => {
            let content = message(&response)
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if content.is_empty() {
                failed("empty completion at the advertised context")
            } else {
                passed(Some(format!("accepted ~{tokens} prompt tokens")))
            }
        }
        Err(error) => failed(error),
    }
}

async fn complete(provider: &Arc<dyn Provider>, body: Value) -> Result<Value, String> {
    let response = provider
        .chat(ChatRequest { body })
        .await
        .map_err(|error| error.to_string())?;
    match response.body {
        ChatBody::Full(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|error| format!("probe response is not JSON: {error}")),
        ChatBody::Stream(_) => Err("probe received a streamed response".to_owned()),
    }
}

fn message(response: &Value) -> &Value {
    response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .unwrap_or(&Value::Null)
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    value.chars().take(limit).collect::<String>() + "…"
}

/// Update the in-memory evidence and persist every probe unless this is a dry
/// run. The caller re-applies the catalog afterwards.
pub fn persist(
    evidence: &mut Evidence,
    runtime: Option<&RuntimeState>,
    outcomes: &[AdmissionOutcome],
    dry_run: bool,
) {
    for outcome in outcomes {
        if !dry_run {
            for record in
                outcome
                    .probes
                    .records(&outcome.provider, &outcome.model, &outcome.version)
            {
                if let Some(runtime) = runtime {
                    runtime.record_evidence(record);
                }
            }
        }
        evidence.insert(
            &outcome.provider,
            &outcome.model,
            &outcome.version,
            outcome.probes.clone(),
        );
    }
}

/// One-shot evidence write for `init`/`admit`.
pub fn persist_to_path(
    path: &std::path::Path,
    outcomes: &[AdmissionOutcome],
) -> anyhow::Result<()> {
    let mut records = Vec::new();
    for outcome in outcomes {
        records.extend(
            outcome
                .probes
                .records(&outcome.provider, &outcome.model, &outcome.version),
        );
    }
    crate::store::append_evidence(path, &records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Capabilities, Pricing};

    fn model() -> UpstreamModel {
        UpstreamModel {
            id: "m".to_owned(),
            context_length: Some(131_072),
            max_output_tokens: Some(4_096),
            text_output: true,
            pricing: Some(Pricing {
                prompt: 0.000001,
                completion: 0.000002,
            }),
            supported_parameters: vec!["tools".to_owned()],
            capabilities: Capabilities::default(),
        }
    }

    #[test]
    fn version_changes_when_behaviour_changes() {
        let first = model_version(&model());
        let mut changed = model();
        changed.context_length = Some(200_000);
        assert_ne!(first, model_version(&changed));
        assert_eq!(model_version(&model()), first);
    }

    #[test]
    fn a_failed_smoke_is_not_routable() {
        let probes = ProbeSet {
            smoke: Some(Probe {
                passed: false,
                detail: Some("empty completion".to_owned()),
                at: 0,
            }),
            ..ProbeSet::default()
        };
        assert!(!probes.smoke_passed());
        assert!(
            probes.is_complete(&model()),
            "a failed smoke is a verdict for this version, not a retry loop"
        );
    }

    #[test]
    fn context_probe_is_not_required_below_32k() {
        let mut small = model();
        small.context_length = Some(8_192);
        let probes = ProbeSet {
            smoke: Some(Probe {
                passed: true,
                detail: None,
                at: 0,
            }),
            tools: Some(Probe {
                passed: true,
                detail: None,
                at: 0,
            }),
            json: Some(Probe {
                passed: true,
                detail: None,
                at: 0,
            }),
            context: None,
        };
        assert!(probes.is_complete(&small));
    }
}

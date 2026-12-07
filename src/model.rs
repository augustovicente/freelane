//! The vendor-neutral model shape discovered from `GET /models`.

use serde_json::Value;

/// What a model can do, as declared (M3 will verify it by probing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub tools: bool,
    pub vision: bool,
    pub json_schema: bool,
}

impl Capabilities {
    pub fn from_supported_parameters(parameters: &[String]) -> Self {
        let has = |needle: &str| parameters.iter().any(|value| value == needle);
        Self {
            tools: has("tools")
                || has("tool_choice")
                || has("function_calling")
                || has("tool_calling"),
            vision: has("vision") || has("image") || has("image_input") || has("multimodal"),
            json_schema: has("structured_outputs")
                || has("response_format")
                || has("json_schema")
                || has("json_mode"),
        }
    }
}

/// Prices are per token, exactly as OpenAI-compatible catalogs report them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    pub prompt: f64,
    pub completion: f64,
}

impl Pricing {
    pub fn is_zero(&self) -> bool {
        self.prompt == 0.0 && self.completion == 0.0
    }

    pub fn input_per_mtok(&self) -> f64 {
        self.prompt * 1_000_000.0
    }

    pub fn output_per_mtok(&self) -> f64 {
        self.completion * 1_000_000.0
    }
}

/// One model as reported upstream. Unknown or missing fields stay `None`
/// instead of failing the whole catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamModel {
    pub id: String,
    pub context_length: Option<u64>,
    /// The model's own completion ceiling, the clamp for `max_tokens`.
    pub max_output_tokens: Option<u64>,
    /// False for text-to-audio/image generators: a chat completion must not
    /// be routed into them, however cheap they are.
    pub text_output: bool,
    pub pricing: Option<Pricing>,
    pub supported_parameters: Vec<String>,
    pub capabilities: Capabilities,
}

impl UpstreamModel {
    /// A placeholder for a pinned model the catalog has not seen (for example
    /// because the provider is down). Free rules that do not need pricing can
    /// still decide eligibility.
    pub fn unknown(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            context_length: None,
            max_output_tokens: None,
            text_output: true,
            pricing: None,
            supported_parameters: Vec::new(),
            capabilities: Capabilities::default(),
        }
    }
}

/// Parse a `/models` response body. Accepts `{ "data": [...] }`, `{ "models": [...] }`
/// and a bare array, because providers in the wild do all three.
pub fn parse_model_list(body: &str) -> Result<Vec<UpstreamModel>, String> {
    let value: Value = serde_json::from_str(body).map_err(|err| err.to_string())?;

    let array = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .ok_or_else(|| "expected an object with `data` or a bare array".to_owned())?;

    Ok(array.iter().filter_map(parse_model).collect())
}

fn parse_model(value: &Value) -> Option<UpstreamModel> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?.trim().to_owned();
    if id.is_empty() {
        return None;
    }

    let context_length = ["context_length", "context_window", "max_context_length"]
        .iter()
        .find_map(|key| object.get(*key).and_then(as_u64))
        // Copilot nests the limits under `capabilities`.
        .or_else(|| {
            object
                .get("capabilities")
                .and_then(|capabilities| capabilities.pointer("/limits/max_context_window_tokens"))
                .and_then(as_u64)
        });

    let pricing = object.get("pricing").and_then(parse_pricing);

    let max_output_tokens = [
        "max_output_tokens",
        "max_completion_tokens",
        "output_token_limit",
    ]
    .iter()
    .find_map(|key| object.get(*key).and_then(as_u64))
    .or_else(|| {
        object
            .get("capabilities")
            .and_then(|capabilities| capabilities.pointer("/limits/max_output_tokens"))
            .and_then(as_u64)
    })
    .or_else(|| {
        object
            .get("top_provider")
            .and_then(|value| value.get("max_completion_tokens"))
            .and_then(as_u64)
    })
    .or_else(|| {
        object
            .get("limit")
            .and_then(|value| value.get("output"))
            .and_then(as_u64)
    });

    let text_output = parse_text_output(object);

    let mut supported_parameters = object
        .get("supported_parameters")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if supported_parameters.is_empty() {
        // Copilot reports capabilities rather than OpenAI's
        // `supported_parameters` list.
        if object
            .get("capabilities")
            .and_then(|capabilities| capabilities.pointer("/supports/tool_calls"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            supported_parameters.push("tools".to_owned());
        }
        if object
            .get("capabilities")
            .and_then(|capabilities| capabilities.pointer("/supports/vision"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            supported_parameters.push("vision".to_owned());
        }
        if object
            .get("capabilities")
            .and_then(|capabilities| capabilities.pointer("/supports/structured_outputs"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            supported_parameters.push("response_format".to_owned());
        }
    }

    Some(UpstreamModel {
        id,
        context_length,
        max_output_tokens,
        text_output,
        pricing,
        capabilities: Capabilities::from_supported_parameters(&supported_parameters),
        supported_parameters,
    })
}

/// A model without explicit modality metadata is assumed to answer in text.
fn parse_text_output(object: &serde_json::Map<String, Value>) -> bool {
    let outputs = object
        .get("output_modalities")
        .and_then(Value::as_array)
        .or_else(|| {
            object
                .get("architecture")
                .and_then(|value| value.get("output_modalities"))
                .and_then(Value::as_array)
        });

    if let Some(outputs) = outputs {
        return outputs
            .iter()
            .filter_map(Value::as_str)
            .any(|modality| modality.eq_ignore_ascii_case("text"));
    }

    if let Some(modality) = object
        .get("architecture")
        .and_then(|value| value.get("modality"))
        .and_then(Value::as_str)
    {
        if let Some((_, output)) = modality.split_once("->") {
            return output
                .split('+')
                .any(|part| part.trim().eq_ignore_ascii_case("text"));
        }
    }

    true
}

fn parse_pricing(value: &Value) -> Option<Pricing> {
    let object = value.as_object()?;
    let prompt = object.get("prompt").and_then(as_f64)?;
    let completion = object.get("completion").and_then(as_f64)?;
    Some(Pricing { prompt, completion })
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openrouter_shape_and_ignores_unknown_fields() {
        let body = r#"{
            "data": [{
                "id": "vendor/model:free",
                "context_length": 131072,
                "pricing": {"prompt": "0", "completion": "0.000001"},
                "supported_parameters": ["tools", "response_format"],
                "architecture": {"modality": "text->text"},
                "weird": true
            }]
        }"#;
        let models = parse_model_list(body).expect("models");
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model.id, "vendor/model:free");
        assert_eq!(model.context_length, Some(131_072));
        assert_eq!(
            model.pricing,
            Some(Pricing {
                prompt: 0.0,
                completion: 0.000001
            })
        );
        assert!(model.capabilities.tools);
        assert!(model.capabilities.json_schema);
        assert!(!model.capabilities.vision);
    }

    #[test]
    fn context_window_alias_and_string_values_are_tolerated() {
        let body = r#"{"models":[{"id":"m","context_window":"65536"}]}"#;
        let models = parse_model_list(body).expect("models");
        assert_eq!(models[0].context_length, Some(65_536));
        assert!(models[0].pricing.is_none());
    }

    #[test]
    fn bare_arrays_work() {
        let models =
            parse_model_list(r#"[{"id":"a"},{"id":"b","context_length":1}]"#).expect("models");
        assert_eq!(models.len(), 2);
    }

    #[test]
    fn output_limit_and_output_modality_are_parsed() {
        let body = r#"{"data":[
            {"id":"chat","limit":{"output":4096},"architecture":{"modality":"text->text"}},
            {"id":"audio","top_provider":{"max_completion_tokens":2048},
             "architecture":{"output_modalities":["audio"]}},
            {"id":"audio-style","architecture":{"modality":"text->audio+text"}}
        ]}"#;
        let models = parse_model_list(body).expect("models");
        assert_eq!(models[0].max_output_tokens, Some(4_096));
        assert!(models[0].text_output);
        assert_eq!(models[1].max_output_tokens, Some(2_048));
        assert!(!models[1].text_output);
        assert!(models[2].text_output);
    }

    #[test]
    fn entries_without_ids_are_skipped() {
        let models =
            parse_model_list(r#"{"data":[{"object":"model"},{"id":"ok"}]}"#).expect("models");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "ok");
    }
}

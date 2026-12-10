//! `lanemux models`: the ranked candidate set a mode would route over.
//!
//! The gateway, not the CLI, does the ranking. `GET /_system/route` runs the
//! same eligibility filter and objective a real request would get, then stops
//! before dispatch. This module asks, optionally filters for display, and
//! prints; it never reads the database and never re-derives a score.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::Value;

use crate::config::{AuthMode, Config, ConfigError, resolve_config_path};
use crate::setup::{self, SetupEnv};

/// How long the route query may take before it reads as "not serving",
/// matching `doctor`'s health timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);

/// Options for [`run`]. Every field defaults, so bare `lanemux models` works.
#[derive(Debug, Clone, Default)]
pub struct ModelsOptions {
    pub config_path: Option<PathBuf>,
    /// A mode or `<mode>-<class>` id; `None` means `auto`.
    pub model: Option<String>,
    /// Restrict both sections to one provider.
    pub provider: Option<String>,
    /// Print the `/_system/route` shape instead of the table.
    pub json: bool,
    /// Optional display cap. Absent by default: every candidate is listed.
    pub limit: Option<usize>,
}

/// The endpoint shape, decoded for the text view.
#[derive(Debug, Deserialize)]
struct RouteResponse {
    model: String,
    mode: String,
    #[serde(default)]
    candidates: Vec<CandidateView>,
    #[serde(default)]
    excluded: Vec<ExcludedView>,
}

#[derive(Debug, Deserialize)]
struct CandidateView {
    rank: usize,
    provider: String,
    model: String,
    score: f64,
    #[serde(default)]
    why: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ExcludedView {
    provider: String,
    #[serde(default)]
    model: Option<String>,
    reason: String,
}

enum FetchError {
    /// Nothing answered, or the answer could not be read as JSON.
    Unreachable(String),
    /// The gateway answered with an error; show its own message.
    Answered(String),
}

pub async fn run(options: ModelsOptions) -> anyhow::Result<()> {
    let (config, _path) = match resolve_config_path(options.config_path.clone()) {
        Ok(path) => (Config::load(&path)?, Some(path)),
        // `models` is a client, not the server: no config still knows the
        // defaults.
        Err(ConfigError::NotFound { .. }) => (Config::parse("")?, None),
        Err(error) => return Err(error.into()),
    };

    let origin = crate::dashboard::origin(&config.server.bind, config.server.port);
    let env = SetupEnv::production();
    let key = setup::load_client_key(&env).map(|secret| secret.expose().to_owned());
    if config.server.auth == AuthMode::Bearer && key.is_none() {
        not_serving("no client key; run `lanemux init` or `lanemux key`");
    }

    let client = reqwest::Client::builder()
        .user_agent(format!("lanemux/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(FETCH_TIMEOUT)
        .build()
        .context("building the models HTTP client")?;

    let model = options.model.clone().unwrap_or_else(|| "auto".to_owned());
    let encoded = url::form_urlencoded::byte_serialize(model.as_bytes()).collect::<String>();
    let url = format!("{origin}/_system/route?model={encoded}");

    match fetch(&client, &url, key.as_deref()).await {
        Ok(payload) => print_payload(payload, &options)?,
        Err(FetchError::Unreachable(reason)) => not_serving(&reason),
        Err(FetchError::Answered(message)) => {
            eprintln!("lanemux models: {message}");
            std::process::exit(1);
        }
    }
    Ok(())
}

fn not_serving(reason: &str) -> ! {
    println!("not serving ({reason})");
    std::process::exit(1)
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    key: Option<&str>,
) -> Result<Value, FetchError> {
    let mut request = client.get(url).timeout(FETCH_TIMEOUT);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return Err(FetchError::Unreachable(format!(
                "{url}: no answer within {}s",
                FETCH_TIMEOUT.as_secs()
            )));
        }
        Err(error) => return Err(FetchError::Unreachable(format!("{url}: {error}"))),
    };
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| FetchError::Unreachable(format!("{url}: {error}")))?;
    if !status.is_success() {
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("HTTP {status} from {url}"));
        return Err(FetchError::Answered(message));
    }
    serde_json::from_str(&body)
        .map_err(|error| FetchError::Answered(format!("{url}: invalid JSON: {error}")))
}

fn print_payload(payload: Value, options: &ModelsOptions) -> anyhow::Result<()> {
    if options.json {
        // `--json` is the endpoint shape. `--provider` and `--limit` only
        // remove entries the person asked to remove; nothing is reshaped.
        let filtered = filter_payload(payload, options.provider.as_deref(), options.limit);
        println!("{}", serde_json::to_string_pretty(&filtered)?);
        return Ok(());
    }

    let payload = filter_payload(payload, options.provider.as_deref(), None);
    let response: RouteResponse =
        serde_json::from_value(payload).context("decoding /_system/route")?;
    let text = render(&response, options.limit);
    let mut stdout = std::io::stdout();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn filter_payload(mut payload: Value, provider: Option<&str>, limit: Option<usize>) -> Value {
    if let Some(provider) = provider {
        for key in ["candidates", "excluded"] {
            if let Some(list) = payload.get_mut(key).and_then(Value::as_array_mut) {
                list.retain(|entry| {
                    entry.get("provider").and_then(Value::as_str) == Some(provider)
                });
            }
        }
    }
    if let Some(limit) = limit {
        if let Some(list) = payload.get_mut("candidates").and_then(Value::as_array_mut) {
            list.truncate(limit);
        }
    }
    payload
}

fn render(response: &RouteResponse, limit: Option<usize>) -> String {
    let total = response.candidates.len();
    let shown = limit.map(|limit| limit.min(total)).unwrap_or(total);
    let mut out = String::new();

    out.push_str(&format!("{}  →  mode {}", response.model, response.mode));
    if let Some(class) = class_suffix(&response.model, &response.mode) {
        out.push_str(&format!("  ·  class {class}"));
    }
    out.push_str(&format!(
        "  ·  {}  ·  {} excluded\n\n",
        count(total, "candidate"),
        response.excluded.len()
    ));

    out.push_str(&format!(
        "  {:>2}  {:<40}  {:<10}  {:>5}  {}\n",
        "#", "MODEL", "PROVIDER", "SCORE", "WHY"
    ));
    for candidate in response.candidates.iter().take(shown) {
        out.push_str(&format!(
            "  {:>2}  {:<40}  {:<10}  {:>5.3}  {}\n",
            candidate.rank,
            format!("{}/{}", candidate.provider, candidate.model),
            candidate.provider,
            candidate.score,
            candidate.why.join(" · ")
        ));
    }
    if total == 0 {
        out.push_str("  (no candidate survives this mode's filters)\n");
    }
    if shown < total {
        let hidden = total - shown;
        let noun = if hidden == 1 {
            "candidate"
        } else {
            "candidates"
        };
        out.push_str(&format!(
            "  … {hidden} more {noun} not shown (--limit {shown})\n"
        ));
    }

    out.push_str("\nEXCLUDED\n");
    if response.excluded.is_empty() {
        out.push_str("  (nothing excluded)\n");
    }
    for entry in &response.excluded {
        let id = match &entry.model {
            Some(model) => format!("{}/{}", entry.provider, model),
            None => entry.provider.clone(),
        };
        out.push_str(&format!("  {:<44}  {}\n", id, entry.reason));
    }

    out.push('\n');
    out.push_str(
        "SCORE is the mode's objective score, not a quality number: it weighs the mode's \
         primary term, health and any scarcity or confidence penalty.\n",
    );
    if response.model.ends_with("-raw") && response.model != response.mode {
        out.push_str(
            "-raw only turns compression off for this request; the candidate set and order \
             are identical.\n",
        );
    }
    if limit.is_none() {
        out.push_str(
            "Candidates plus exclusions are the complete set the router considered; nothing is \
             capped or sampled.\n",
        );
    }
    out
}

/// `low-smart` -> `smart`, `auto-raw` -> none, a mode literally named
/// `client-fast` -> none because the request resolved to that exact mode.
fn class_suffix(model: &str, mode: &str) -> Option<&'static str> {
    if model == mode {
        return None;
    }
    let base = model.strip_suffix("-raw").unwrap_or(model);
    let (stem, suffix) = base.rsplit_once('-')?;
    if stem != "auto" && stem != mode {
        return None;
    }
    match suffix {
        "fast" => Some("fast"),
        "smart" => Some("smart"),
        "long" => Some("long"),
        "vision" => Some("vision"),
        _ => None,
    }
}

fn count(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> RouteResponse {
        RouteResponse {
            model: "auto".to_owned(),
            mode: "free".to_owned(),
            candidates: vec![
                CandidateView {
                    rank: 1,
                    provider: "copilot".to_owned(),
                    model: "gpt-4.1".to_owned(),
                    score: 0.895,
                    why: vec![
                        "quality 0.94".to_owned(),
                        "health 0.97".to_owned(),
                        "scarcity 0.57".to_owned(),
                    ],
                },
                CandidateView {
                    rank: 2,
                    provider: "openrouter".to_owned(),
                    model: "nvidia/nemotron-3-ultra:free".to_owned(),
                    score: 0.842,
                    why: vec!["quality 0.71".to_owned(), "health 0.80".to_owned()],
                },
            ],
            excluded: vec![ExcludedView {
                provider: "openrouter".to_owned(),
                model: Some("amazon/nova-lite-v1".to_owned()),
                reason: "price $0.0600/Mtok input exceeds mode `low` ceiling".to_owned(),
            }],
        }
    }

    #[test]
    fn the_table_is_ranked_and_the_footer_separates_score_from_quality() {
        let text = render(&response(), None);
        assert!(text.starts_with("auto  →  mode free  ·  2 candidates  ·  1 excluded"));
        assert!(text.contains("  1  copilot/gpt-4.1"));
        assert!(text.contains("0.895"));
        assert!(text.contains("quality 0.94 · health 0.97 · scarcity 0.57"));
        assert!(text.contains("openrouter/amazon/nova-lite-v1"));
        assert!(text.contains("SCORE is the mode's objective score, not a quality number"));
        assert!(text.contains("complete set"));
    }

    #[test]
    fn limit_never_pretends_the_hidden_tail_does_not_exist() {
        let text = render(&response(), Some(1));
        assert!(text.contains("  1  copilot/gpt-4.1"));
        assert!(!text.contains("  2  openrouter/nvidia"));
        assert!(text.contains("1 more candidate not shown (--limit 1)"));
        assert!(!text.contains("complete set"));
    }

    #[test]
    fn class_and_raw_ids_are_named_without_inventing_a_mode() {
        assert_eq!(class_suffix("low-smart", "low"), Some("smart"));
        assert_eq!(class_suffix("auto-fast", "free"), Some("fast"));
        assert_eq!(class_suffix("auto-raw", "free"), None);
        assert_eq!(class_suffix("client-fast", "client-fast"), None);
        assert_eq!(class_suffix("free", "free"), None);
    }
}

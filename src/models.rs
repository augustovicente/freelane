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
    /// The raw objective score.
    score: f64,
    /// The ordered score to print. Older gateways omit it; fall back to
    /// `score`.
    #[serde(default)]
    effective_score: Option<f64>,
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
            candidate.effective_score.unwrap_or(candidate.score),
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

    out.push_str(&format!("\nEXCLUDED ({})\n", response.excluded.len()));
    if response.excluded.is_empty() {
        out.push_str("  (nothing excluded)\n");
    }
    for group in group_exclusions(&response.excluded) {
        out.push_str(&format!("\n  {} — {}\n", group.label, group.entries.len()));
        for entry in &group.entries {
            match &entry.detail {
                Some(detail) => out.push_str(&format!("    {:<40}  {}\n", entry.id, detail)),
                None => out.push_str(&format!("    {}\n", entry.id)),
            }
        }
    }

    out.push('\n');
    out.push_str(
        "SCORE is the ordered score the mode used, not a quality number: it weighs the mode's \
         primary term, health and any scarcity or confidence penalty, and applies the metered \
         demotion where `free` does.\n",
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

struct ExclusionRow {
    id: String,
    detail: Option<String>,
}

struct ExclusionGroup {
    label: String,
    entries: Vec<ExclusionRow>,
}

/// Presentation-only grouping. Every exclusion lands in exactly one bucket,
/// so the header total and the sum of the group counts are the same number by
/// construction. Groups run in descending count (label breaks ties), rows in
/// alphabetical id order, and nothing is dropped.
fn group_exclusions(excluded: &[ExcludedView]) -> Vec<ExclusionGroup> {
    let mut buckets: std::collections::BTreeMap<String, Vec<ExclusionRow>> =
        std::collections::BTreeMap::new();
    for entry in excluded {
        let (label, detail) = classify(&entry.reason);
        let id = match &entry.model {
            Some(model) => format!("{}/{}", entry.provider, model),
            None => entry.provider.clone(),
        };
        buckets
            .entry(label)
            .or_default()
            .push(ExclusionRow { id, detail });
    }

    let mut groups = buckets
        .into_iter()
        .map(|(label, mut entries)| {
            entries.sort_by(|left, right| left.id.cmp(&right.id));
            ExclusionGroup { label, entries }
        })
        .collect::<Vec<_>>();
    groups.sort_by(|left, right| {
        right
            .entries
            .len()
            .cmp(&left.entries.len())
            .then(left.label.cmp(&right.label))
    });
    groups
}

/// Map the router's full reason string to a short presentation bucket and an
/// optional per-row detail. The router's wording is unchanged; this is only
/// how the text view groups it.
fn classify(reason: &str) -> (String, Option<String>) {
    if let Some((mode, detail)) = price_ceiling(reason) {
        return (format!("over {mode} ceiling"), Some(detail));
    }
    if reason.starts_with("price unknown") {
        return ("no price".to_owned(), None);
    }
    if reason.contains("missing required capability: tool calling") {
        return ("missing tools".to_owned(), None);
    }
    if reason.contains("missing required capability: image input") {
        return ("missing vision".to_owned(), None);
    }
    if reason.contains("missing required capability: json_schema") {
        return ("missing json_schema".to_owned(), None);
    }
    if let Some(detail) = context_detail(reason) {
        return ("context too small".to_owned(), Some(detail));
    }
    if reason.contains("output modality is not text") {
        return ("audio modality".to_owned(), None);
    }
    if let Some(detail) = breaker_detail(reason) {
        return ("breaker open".to_owned(), detail);
    }
    if let Some(detail) = quota_detail(reason) {
        return ("quota exhausted".to_owned(), Some(detail));
    }
    if let Some(detail) = quality_floor(reason) {
        return ("below quality floor".to_owned(), Some(detail));
    }
    if reason.contains("unknown_quality = strict") {
        return ("unknown quality".to_owned(), None);
    }
    if let Some(detail) = budget_detail(reason) {
        return ("budget exhausted".to_owned(), Some(detail));
    }
    if let Some(detail) = request_cost_cap(reason) {
        return ("over request cost cap".to_owned(), Some(detail));
    }
    if reason.contains("numeric heuristic excludes search-tuned model") {
        return ("numeric heuristic".to_owned(), None);
    }
    if reason.contains("on-device is the last resort") {
        return ("on-device last resort".to_owned(), None);
    }
    if reason.contains("meta-router is not a model") {
        return ("meta-router".to_owned(), None);
    }
    if let Some(detail) = reason.strip_prefix("admission failed: ") {
        return ("admission failed".to_owned(), Some(detail.to_owned()));
    }
    (reason.to_owned(), None)
}

fn price_ceiling(reason: &str) -> Option<(String, String)> {
    let rest = reason.strip_prefix("price $")?;
    let (input, rest) = rest.split_once("/Mtok input, $")?;
    let (output, rest) = rest.split_once("/Mtok output exceeds mode `")?;
    let (mode, _) = rest.split_once("` ceiling ")?;
    Some((mode.to_owned(), format!("${input}/${output} per Mtok")))
}

fn context_detail(reason: &str) -> Option<String> {
    if let Some(required) = reason.strip_prefix("context length unknown, required at least ") {
        return Some(format!("unknown < {required}"));
    }
    let rest = reason.strip_prefix("context ")?;
    let (context, rest) = rest.split_once(" < ")?;
    if let Some(minimum) = rest.strip_prefix("class minimum ") {
        return Some(format!("{context} < {minimum}"));
    }
    if let Some(required) = rest.strip_prefix("required ") {
        let required = required.split_whitespace().next().unwrap_or(required);
        return Some(format!("{context} < {required} required"));
    }
    None
}

fn breaker_detail(reason: &str) -> Option<Option<String>> {
    let rest = reason.strip_prefix("breaker open")?.trim();
    let rest = rest.strip_prefix("until ").unwrap_or(rest);
    if rest.is_empty() {
        Some(None)
    } else {
        Some(Some(rest.to_owned()))
    }
}

fn quota_detail(reason: &str) -> Option<String> {
    for kind in ["monthly", "rpd", "rpm"] {
        let prefix = format!("{kind} quota exhausted");
        let Some(rest) = reason.strip_prefix(&prefix) else {
            continue;
        };
        let rest = rest.trim();
        let rest = rest.strip_prefix("until ").unwrap_or(rest);
        let rest = rest
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
            .unwrap_or(rest);
        return Some(format!("{kind} {rest}").trim_end().to_owned());
    }
    None
}

fn quality_floor(reason: &str) -> Option<String> {
    let rest = reason.strip_prefix("quality ")?;
    let (quality, rest) = rest.split_once(" below mode `")?;
    let (mode, floor) = rest.split_once("` floor ")?;
    Some(format!("{quality} < {floor} ({mode})"))
}

fn budget_detail(reason: &str) -> Option<String> {
    let rest = reason.strip_prefix("mode `")?;
    let (mode, rest) = rest.split_once("` budget exhausted: ")?;
    Some(format!("{mode}: {rest}"))
}

fn request_cost_cap(reason: &str) -> Option<String> {
    let rest = reason.strip_prefix("worst-case request cost $")?;
    let (worst, rest) = rest.split_once(" exceeds mode `")?;
    let (mode, cap) = rest.split_once("` max_request_cost $")?;
    Some(format!("${worst} > ${cap} ({mode})"))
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
                    effective_score: None,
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
                    effective_score: None,
                    why: vec!["quality 0.71".to_owned(), "health 0.80".to_owned()],
                },
            ],
            excluded: vec![ExcludedView {
                provider: "openrouter".to_owned(),
                model: Some("amazon/nova-lite-v1".to_owned()),
                reason: "price $0.0600/Mtok input, $0.2400/Mtok output exceeds mode `low` \
                         ceiling $0.0500/$0.1000"
                    .to_owned(),
            }],
        }
    }

    fn excluded(provider: &str, model: &str, reason: &str) -> ExcludedView {
        ExcludedView {
            provider: provider.to_owned(),
            model: Some(model.to_owned()),
            reason: reason.to_owned(),
        }
    }

    fn group_headers(text: &str) -> Vec<(String, usize)> {
        text.lines()
            .filter_map(|line| {
                let line = line.strip_prefix("  ")?;
                if line.starts_with(' ') {
                    return None;
                }
                let (label, count) = line.rsplit_once(" — ")?;
                Some((label.to_owned(), count.parse().ok()?))
            })
            .collect()
    }

    fn rows_after_group<'a>(text: &'a str, label: &str) -> Vec<&'a str> {
        let marker = format!("  {label} — ");
        let mut lines = text.lines().skip_while(|line| !line.starts_with(&marker));
        let _ = lines.next();
        lines
            .take_while(|line| line.starts_with("    "))
            .map(|line| line.split_whitespace().next().unwrap_or(""))
            .collect()
    }

    #[test]
    fn exclusions_are_grouped_by_count_with_alphabetical_rows() {
        let mut response = response();
        response.excluded = vec![
            excluded(
                "openrouter",
                "b-model",
                "price $0.0600/Mtok input, $0.2400/Mtok output exceeds mode `free` ceiling $0.0000/$0.0000",
            ),
            excluded(
                "opencode",
                "c-model",
                "price $2.0000/Mtok input, $6.0000/Mtok output exceeds mode `free` ceiling $0.0000/$0.0000",
            ),
            excluded(
                "openrouter",
                "a-model",
                "price $0.1000/Mtok input, $0.4000/Mtok output exceeds mode `free` ceiling $0.0000/$0.0000",
            ),
            excluded(
                "copilot",
                "unpriced",
                "price unknown; mode `free` has a finite max_request_cost",
            ),
            excluded(
                "copilot",
                "z-no-tools",
                "missing required capability: tool calling",
            ),
            excluded(
                "openrouter",
                "a-no-tools",
                "missing required capability: tool calling",
            ),
            excluded("acme", "tiny", "context 16384 < class minimum 65536"),
            excluded("acme", "audio", "output modality is not text"),
            excluded(
                "copilot",
                "flaky",
                "breaker open until 2026-12-10T20:00:00Z (429 opened a 41s cooldown)",
            ),
            excluded(
                "opencode",
                "spent",
                "monthly quota exhausted until 2027-01-01T00:00:00Z (learned from upstream)",
            ),
        ];

        let text = render(&response, None);
        assert!(text.contains("EXCLUDED (10)"), "{text}");

        let headers = group_headers(&text);
        assert_eq!(
            headers,
            vec![
                ("over free ceiling".to_owned(), 3),
                ("missing tools".to_owned(), 2),
                ("audio modality".to_owned(), 1),
                ("breaker open".to_owned(), 1),
                ("context too small".to_owned(), 1),
                ("no price".to_owned(), 1),
                ("quota exhausted".to_owned(), 1),
            ],
            "{text}"
        );
        assert_eq!(
            headers.iter().map(|(_, count)| count).sum::<usize>(),
            response.excluded.len()
        );

        // Groups descending, and alphabetical inside a group.
        assert_eq!(
            rows_after_group(&text, "over free ceiling"),
            vec![
                "opencode/c-model",
                "openrouter/a-model",
                "openrouter/b-model"
            ]
        );
        assert_eq!(
            rows_after_group(&text, "missing tools"),
            vec!["copilot/z-no-tools", "openrouter/a-no-tools"]
        );
        assert!(text.contains("$0.0600/$0.2400 per Mtok"), "{text}");
        assert!(text.contains("16384 < 65536"), "{text}");

        // Every row is printed exactly once; nothing is truncated.
        for id in [
            "openrouter/b-model",
            "opencode/c-model",
            "openrouter/a-model",
            "copilot/unpriced",
            "copilot/z-no-tools",
            "openrouter/a-no-tools",
            "acme/tiny",
            "acme/audio",
            "copilot/flaky",
            "opencode/spent",
        ] {
            assert_eq!(text.matches(id).count(), 1, "{id} in {text}");
        }
    }

    fn printed_scores(text: &str) -> Vec<f64> {
        text.lines()
            .filter_map(|line| {
                let tokens = line.split_whitespace().collect::<Vec<_>>();
                if tokens.len() > 4 && tokens[0].parse::<usize>().is_ok() {
                    tokens[3].parse().ok()
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn the_printed_score_is_the_ordered_score_and_never_ascends() {
        let mut response = response();
        response.candidates = vec![
            CandidateView {
                rank: 1,
                provider: "openrouter".to_owned(),
                model: "nvidia/nemotron-3-nano:free".to_owned(),
                score: 0.647,
                effective_score: Some(0.647),
                why: vec!["quality 0.76".to_owned(), "health 1.00".to_owned()],
            },
            CandidateView {
                rank: 2,
                provider: "copilot".to_owned(),
                model: "gpt-4.1".to_owned(),
                score: 0.867,
                effective_score: Some(0.612),
                why: vec![
                    "quality 0.94".to_owned(),
                    "metered".to_owned(),
                    "deprioritised (raw 0.867, effective 0.612)".to_owned(),
                ],
            },
            CandidateView {
                rank: 3,
                provider: "copilot".to_owned(),
                model: "gpt-4o".to_owned(),
                score: 0.856,
                effective_score: Some(0.604),
                why: vec![
                    "quality 0.92".to_owned(),
                    "metered".to_owned(),
                    "deprioritised (raw 0.856, effective 0.604)".to_owned(),
                ],
            },
        ];

        let text = render(&response, None);
        let scores = printed_scores(&text);
        assert_eq!(scores, vec![0.647, 0.612, 0.604], "{text}");
        assert!(
            scores.windows(2).all(|pair| pair[0] >= pair[1]),
            "SCORE ascends: {scores:?}"
        );
        assert!(text.contains("raw 0.867"), "{text}");
        assert!(text.contains("effective 0.612"), "{text}");
        assert!(text.contains("ordered score"), "{text}");
    }

    #[test]
    fn the_table_is_ranked_and_the_footer_separates_score_from_quality() {
        let text = render(&response(), None);
        assert!(text.starts_with("auto  →  mode free  ·  2 candidates  ·  1 excluded"));
        assert!(text.contains("  1  copilot/gpt-4.1"));
        assert!(text.contains("0.895"));
        assert!(text.contains("quality 0.94 · health 0.97 · scarcity 0.57"));
        assert!(text.contains("openrouter/amazon/nova-lite-v1"));
        assert!(text.contains("SCORE is the ordered score the mode used, not a quality number"));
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

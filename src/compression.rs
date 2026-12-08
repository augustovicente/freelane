//! Prompt compression: the `caveman` rewrite and the `terse` output directive.
//!
//! Deterministic, in-process and free: no model call, no network, no tokens
//! spent to save tokens. Only prose in `user` and `assistant` content is
//! rewritten. Code, JSON, tool arguments, identifiers, numbers, quoted
//! literals and (by default) system prompts are copied byte for byte.
//!
//! The mechanic follows `wilpel/caveman-compression`: remove predictable
//! grammar while preserving the unpredictable, factual content that defines
//! meaning. The measurement caveat comes from `danielle34/cavewoman`: input
//! compression saves tokens but can change reasoning, so the policy is one
//! explicit `[compression]` setting that applies to every mode; `enabled =
//! false` is the one-line off switch.

use serde_json::{Value, json};

/// One-line default for the `terse` lever. Overridable in `[compression]`.
pub const DEFAULT_TERSE_DIRECTIVE: &str = "Answer telegraphically: no preamble, no filler, no restating the question. Keep every fact, number, path, code block and required format.";

/// The guardrail: a rewrite that saves less than this is discarded and the
/// original prompt is sent unchanged.
pub const DEFAULT_MIN_SAVING: f64 = 0.15;

/// What a mode asks the compression stage to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Caveman,
    Terse,
    CavemanTerse,
}

impl Compression {
    pub const ALL: [Self; 4] = [Self::None, Self::Caveman, Self::Terse, Self::CavemanTerse];

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "none" => Some(Self::None),
            "caveman" => Some(Self::Caveman),
            "terse" => Some(Self::Terse),
            "caveman+terse" => Some(Self::CavemanTerse),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Caveman => "caveman",
            Self::Terse => "terse",
            Self::CavemanTerse => "caveman+terse",
        }
    }

    pub fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    pub fn caveman(self) -> bool {
        matches!(self, Self::Caveman | Self::CavemanTerse)
    }

    pub fn terse(self) -> bool {
        matches!(self, Self::Terse | Self::CavemanTerse)
    }
}

/// The `[compression]` table: one policy and one master switch for every mode.
#[derive(Debug, Clone)]
pub struct CompressionConfig {
    /// Master kill switch. Checked before the policy is read.
    pub enabled: bool,
    /// The one policy every mode uses. `none` keeps the master switch on but
    /// sends every prompt unchanged.
    pub mode: Compression,
    pub min_saving: f64,
    /// Default off. Turning it on logs a warning: compressing a system prompt
    /// can quietly remove an instruction's force.
    pub compress_system: bool,
    pub terse_directive: String,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: Compression::Caveman,
            min_saving: DEFAULT_MIN_SAVING,
            compress_system: false,
            terse_directive: DEFAULT_TERSE_DIRECTIVE.to_owned(),
        }
    }
}

impl CompressionConfig {
    pub fn min_saving_percent(&self) -> u64 {
        (self.min_saving * 100.0).round() as u64
    }
}

/// Which control chose the compression policy for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionSource {
    Global,
    Header,
    ModelId,
}

impl CompressionSource {
    pub const ALL: [Self; 3] = [Self::Global, Self::Header, Self::ModelId];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Header => "header",
            Self::ModelId => "model-id",
        }
    }
}

/// The value of `X-Lanemux-Compression`. `Inherit` is the absent header and
/// leaves the decision to the global setting (or a `-raw` model id).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionChoice {
    Inherit,
    Off,
    Policy(Compression),
}

impl CompressionChoice {
    pub const VALID_VALUES: &'static str = "inherit, off, caveman, terse, caveman+terse";

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "inherit" => Some(Self::Inherit),
            "off" => Some(Self::Off),
            "caveman" => Some(Self::Policy(Compression::Caveman)),
            "terse" => Some(Self::Policy(Compression::Terse)),
            "caveman+terse" => Some(Self::Policy(Compression::CavemanTerse)),
            _ => None,
        }
    }
}

/// What actually happened, carried into the decision header and request log.
#[derive(Debug, Clone, PartialEq)]
pub struct CompressionReport {
    pub policy: Compression,
    pub before: u64,
    pub after: u64,
    pub applied: bool,
    /// True when the master switch or an explicit `off` suppressed a request
    /// that would otherwise have compressed.
    pub suppressed: bool,
    /// Which control chose the policy.
    pub source: CompressionSource,
}

impl CompressionReport {
    /// A pinned request, which is not a mode and therefore never compresses.
    pub fn none() -> Self {
        Self {
            policy: Compression::None,
            before: 0,
            after: 0,
            applied: false,
            suppressed: false,
            source: CompressionSource::Global,
        }
    }

    /// Compression is off for this request. `before` and `after` are equal, so
    /// the decision still explains what it would have saved.
    pub fn suppressed(policy: Compression, source: CompressionSource, body: &Value) -> Self {
        let tokens = estimate_tokens(body);
        Self {
            policy,
            before: tokens,
            after: tokens,
            applied: false,
            suppressed: true,
            source,
        }
    }

    /// The global policy is `none`: nothing ran, but the decision still says so.
    pub fn unchanged(policy: Compression, source: CompressionSource, body: &Value) -> Self {
        let tokens = estimate_tokens(body);
        Self {
            policy,
            before: tokens,
            after: tokens,
            applied: false,
            suppressed: false,
            source,
        }
    }

    pub fn saved_percent(&self) -> u64 {
        if self.before == 0 {
            return 0;
        }
        let saved = self.before.saturating_sub(self.after);
        (saved * 100 + self.before / 2) / self.before
    }

    fn caveman_term(&self) -> String {
        if self.policy.caveman() {
            format!(
                "{} before={} after={} saved={}% applied={}",
                self.policy.as_str(),
                self.before,
                self.after,
                self.saved_percent(),
                self.applied
            )
        } else {
            self.policy.as_str().to_owned()
        }
    }

    /// The term appended to `X-Lanemux-Decision` as `compression=<term>`.
    /// It always names the source, so an override is explainable.
    pub fn decision_term(&self) -> String {
        if self.policy.is_none() || self.suppressed {
            format!(
                "off source={} before={} after={} saved={}%",
                self.source.as_str(),
                self.before,
                self.after,
                self.saved_percent()
            )
        } else if self.policy.terse() && !self.policy.caveman() {
            format!("terse source={}", self.source.as_str())
        } else {
            format!(
                "{} source={} before={} after={} saved={}% applied={}",
                self.policy.as_str(),
                self.source.as_str(),
                self.before,
                self.after,
                self.saved_percent(),
                self.applied
            )
        }
    }

    /// The value of `X-Lanemux-Compression`, or `None` when compression was
    /// never a candidate (`[compression] mode = "none"`).
    pub fn response_header(&self) -> Option<String> {
        if self.suppressed {
            Some("off".to_owned())
        } else if self.policy.is_none() {
            None
        } else if self.policy.terse() && !self.policy.caveman() {
            Some("terse".to_owned())
        } else {
            Some(self.caveman_term())
        }
    }

    /// The value written to the request log. It keeps the long-standing shape
    /// (`compression=caveman before=… after=… saved=…% applied=…`) so existing
    /// logs remain readable; the decision header carries the source.
    pub fn log_value(&self) -> String {
        if self.policy.is_none() || self.suppressed {
            "compression=off".to_owned()
        } else if self.policy.terse() && !self.policy.caveman() {
            "compression=terse".to_owned()
        } else {
            format!("compression={}", self.caveman_term())
        }
    }
}

/// Apply the global compression policy. The caller is responsible for having
/// checked the master switch first; this function re-checks it so no path can
/// bypass it, and reports `off` when the switch suppressed the policy.
pub fn apply(
    policy: Compression,
    body: &Value,
    config: &CompressionConfig,
) -> (Value, CompressionReport) {
    apply_with_source(policy, body, config, CompressionSource::Global)
}

/// Apply a policy chosen by a specific source. The caller resolves the source
/// (global config, `X-Lanemux-Compression` or a `-raw` model id) first.
pub fn apply_with_source(
    policy: Compression,
    body: &Value,
    config: &CompressionConfig,
    source: CompressionSource,
) -> (Value, CompressionReport) {
    if !config.enabled {
        return (
            body.clone(),
            CompressionReport::suppressed(policy, source, body),
        );
    }
    if policy.is_none() {
        return (
            body.clone(),
            CompressionReport::unchanged(policy, source, body),
        );
    }

    let original_before = estimate_tokens(body);
    let mut working = body.clone();
    let rewrite_before = original_before;
    let mut rewrite_after = original_before;
    let mut rewrite_ok = false;

    if policy.caveman() {
        let rewritten = rewrite_messages(body, config.compress_system);
        rewrite_after = estimate_tokens(&rewritten);
        rewrite_ok = rewrite_after <= rewrite_before
            && saving_ratio(rewrite_before, rewrite_after) >= config.min_saving;
        if rewrite_ok {
            working = rewritten;
        }
    }

    if policy.terse() {
        working = append_terse(&working, &config.terse_directive);
    }

    // The guardrail is absolute for the rewrite: never send a longer prompt
    // because of caveman. `terse` is the separate, explicit output lever.
    if policy.caveman() && !policy.terse() && estimate_tokens(&working) > original_before {
        rewrite_ok = false;
        rewrite_after = estimate_tokens(&working);
    }

    let applied = (policy.caveman() && rewrite_ok) || policy.terse();
    let after = if policy.caveman() {
        rewrite_after
    } else {
        estimate_tokens(&working)
    };

    (
        working,
        CompressionReport {
            policy,
            before: rewrite_before,
            after,
            applied,
            suppressed: false,
            source,
        },
    )
}

fn saving_ratio(before: u64, after: u64) -> f64 {
    if before == 0 {
        return 0.0;
    }
    before.saturating_sub(after) as f64 / before as f64
}

/// The normalizer's estimate, reused so the header, the decision log and the
/// cost estimate cannot disagree.
pub fn estimate_tokens(body: &Value) -> u64 {
    crate::router::RequestEstimate::from_body(body).input_tokens
}

fn rewrite_messages(body: &Value, compress_system: bool) -> Value {
    let mut out = body.clone();
    let Some(messages) = out.get_mut("messages").and_then(Value::as_array_mut) else {
        return out;
    };
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let compress = match role {
            "user" | "assistant" => true,
            "system" | "developer" => compress_system,
            _ => false,
        };
        if !compress {
            continue;
        }
        match message.get_mut("content") {
            Some(Value::String(text)) => {
                *text = compress_text(text);
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(kind, "text" | "input_text") {
                        continue;
                    }
                    if let Some(Value::String(text)) = part.get_mut("text") {
                        *text = compress_text(text);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn append_terse(body: &Value, directive: &str) -> Value {
    let directive = directive.trim();
    if directive.is_empty() || body_contains_anywhere(body, directive) {
        return body.clone();
    }
    let mut out = body.clone();
    let Some(messages) = out.get_mut("messages").and_then(Value::as_array_mut) else {
        return out;
    };
    let target = messages
        .iter()
        .position(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        .or_else(|| {
            messages.iter().position(|message| {
                message.get("role").and_then(Value::as_str) == Some("developer")
            })
        });
    match target {
        Some(index) => append_to_content(&mut messages[index], directive),
        None => messages.insert(0, json!({"role": "system", "content": directive})),
    }
    out
}

fn append_to_content(message: &mut Value, directive: &str) {
    match message.get_mut("content") {
        Some(Value::String(text)) => {
            if !text.contains(directive) {
                text.push_str("\n\n");
                text.push_str(directive);
            }
        }
        Some(Value::Array(parts)) => {
            let mut appended = false;
            for part in parts.iter_mut() {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                if !matches!(kind, "text" | "input_text") {
                    continue;
                }
                if let Some(Value::String(text)) = part.get_mut("text") {
                    if !text.contains(directive) {
                        text.push_str("\n\n");
                        text.push_str(directive);
                    }
                    appended = true;
                    break;
                }
            }
            if !appended {
                parts.push(json!({"type": "text", "text": directive}));
            }
        }
        _ => {
            message["content"] = json!(directive);
        }
    }
}

fn body_contains_anywhere(body: &Value, needle: &str) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(|message| match message.get("content") {
        Some(Value::String(text)) => text.contains(needle),
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(needle))
        }),
        _ => false,
    })
}

// ---- the deterministic caveman rewrite ---------------------------------

enum Segment {
    Prose(String),
    Literal(String),
}

fn compress_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let segments = split_segments(&chars);
    let mut out = String::with_capacity(text.len());
    for segment in segments {
        match segment {
            Segment::Literal(literal) => out.push_str(&literal),
            Segment::Prose(prose) => out.push_str(&compress_prose(&prose)),
        }
    }
    out
}

fn split_segments(chars: &[char]) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut prose = String::new();
    let mut index = 0;
    while index < chars.len() {
        let literal_end = match chars[index] {
            '`' => code_span_end(chars, index),
            '{' | '[' => balanced_end(chars, index),
            '"' | '\'' => quoted_end(chars, index),
            _ => None,
        };
        match literal_end {
            Some(end) if end > index => {
                if !prose.is_empty() {
                    segments.push(Segment::Prose(std::mem::take(&mut prose)));
                }
                segments.push(Segment::Literal(chars[index..end].iter().collect()));
                index = end;
            }
            _ => {
                prose.push(chars[index]);
                index += 1;
            }
        }
    }
    if !prose.is_empty() {
        segments.push(Segment::Prose(prose));
    }
    segments
}

fn code_span_end(chars: &[char], start: usize) -> Option<usize> {
    let run = run_length(chars, start, '`');
    let mut index = start + run;
    while index < chars.len() {
        if chars[index] == '`' {
            let closing = run_length(chars, index, '`');
            if closing >= run {
                return Some(index + closing);
            }
            index += closing;
        } else {
            index += 1;
        }
    }
    None
}

fn run_length(chars: &[char], start: usize, needle: char) -> usize {
    let mut length = 0;
    while start + length < chars.len() && chars[start + length] == needle {
        length += 1;
    }
    length
}

fn balanced_end(chars: &[char], start: usize) -> Option<usize> {
    let mut stack = Vec::new();
    let mut index = start;
    let mut in_string: Option<char> = None;
    let mut escaped = false;
    while index < chars.len() {
        let c = chars[index];
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                in_string = None;
            }
            index += 1;
            continue;
        }
        match c {
            '"' | '\'' => in_string = Some(c),
            '{' | '[' => stack.push(c),
            '}' | ']' => {
                let open = stack.pop()?;
                let matches = (open == '{' && c == '}') || (open == '[' && c == ']');
                if !matches {
                    return None;
                }
                if stack.is_empty() {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn quoted_end(chars: &[char], start: usize) -> Option<usize> {
    let quote = chars[start];
    let opening_ok = start == 0
        || chars[start - 1].is_whitespace()
        || matches!(chars[start - 1], '(' | '[' | '{' | ':' | ',' | ';' | '=');
    if !opening_ok {
        return None;
    }
    let mut index = start + 1;
    let mut escaped = false;
    while index < chars.len() {
        let c = chars[index];
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            let followed_ok = index + 1 == chars.len()
                || chars[index + 1].is_whitespace()
                || matches!(
                    chars[index + 1],
                    '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'
                );
            if followed_ok && index > start + 1 {
                return Some(index + 1);
            }
            return None;
        }
        index += 1;
    }
    None
}

fn compress_prose(prose: &str) -> String {
    let leading = prose.chars().next().is_some_and(char::is_whitespace);
    let trailing = prose.chars().last().is_some_and(char::is_whitespace);

    let tokens = prose.split_whitespace().map(Token::new).collect::<Vec<_>>();
    let kept = rewrite_tokens(&tokens);
    let mut out = String::new();
    if leading {
        out.push(' ');
    }
    out.push_str(&capitalize_sentences(&kept.join(" ")));
    if trailing {
        out.push(' ');
    }
    out
}

struct Token {
    raw: String,
    lower: String,
    literal: bool,
}

impl Token {
    fn new(raw: &str) -> Self {
        Self {
            raw: raw.to_owned(),
            lower: strip_trailing_punctuation(raw).to_ascii_lowercase(),
            literal: looks_literal(raw),
        }
    }
}

fn rewrite_tokens(tokens: &[Token]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.literal {
            kept.push(token.raw.clone());
            index += 1;
            continue;
        }

        // Politeness: remove whole phrases, never a negation or modal inside.
        if let Some(width) = politeness_width(tokens, index) {
            index += width;
            continue;
        }
        if token.lower == "please" {
            index += 1;
            continue;
        }
        // Phrase-level grammar tics.
        if let Some(width) = phrase_width(tokens, index) {
            index += width;
            continue;
        }
        if is_article(&token.lower) {
            index += 1;
            continue;
        }
        if token.lower == "that" {
            let previous = last_lower(&kept);
            if previous.as_deref() == Some("sure") || previous.as_deref().is_some_and(is_that_verb)
            {
                index += 1;
                continue;
            }
        }
        kept.push(token.raw.clone());
        index += 1;
    }
    kept
}

fn politeness_width(tokens: &[Token], index: usize) -> Option<usize> {
    let lower = |offset: usize| tokens.get(index + offset).map(|token| token.lower.as_str());
    if lower(0) == Some("i")
        && lower(1) == Some("would")
        && lower(2) == Some("like")
        && lower(3) == Some("you")
        && lower(4) == Some("to")
    {
        return Some(5);
    }
    if lower(0) == Some("i")
        && lower(1) == Some("want")
        && lower(2) == Some("you")
        && lower(3) == Some("to")
    {
        return Some(4);
    }
    if matches!(lower(0), Some("could" | "would" | "can" | "will")) && lower(1) == Some("you") {
        return Some(2);
    }
    None
}

fn phrase_width(tokens: &[Token], index: usize) -> Option<usize> {
    let lower = |offset: usize| tokens.get(index + offset).map(|token| token.lower.as_str());
    if lower(0) == Some("in") && lower(1) == Some("order") && lower(2) == Some("to") {
        return Some(3);
    }
    if lower(0) == Some("due")
        && lower(1) == Some("to")
        && lower(2) == Some("the")
        && lower(3) == Some("fact")
        && lower(4) == Some("that")
    {
        return Some(5);
    }
    None
}

fn is_article(word: &str) -> bool {
    matches!(word, "a" | "an" | "the")
}

fn is_that_verb(word: &str) -> bool {
    matches!(
        word,
        "ensure"
            | "confirm"
            | "check"
            | "note"
            | "verify"
            | "think"
            | "believe"
            | "hope"
            | "say"
            | "show"
            | "know"
            | "suggest"
            | "guarantee"
    )
}

fn last_lower(kept: &[String]) -> Option<String> {
    kept.last()
        .map(|word| strip_trailing_punctuation(word).to_ascii_lowercase())
}

fn strip_trailing_punctuation(word: &str) -> &str {
    word.trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']', '}'])
}

fn looks_literal(word: &str) -> bool {
    let trimmed = strip_leading_punctuation(strip_trailing_punctuation(word));
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("://") || trimmed.starts_with("www.") {
        return true;
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('@')
        || trimmed.contains('_')
        || trimmed.contains('#')
        || trimmed.contains('$')
        || trimmed.contains('=')
    {
        return true;
    }
    if trimmed.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    if trimmed.contains('-') {
        return true;
    }
    if trimmed.trim_end_matches('.').contains('.') {
        return true;
    }
    let chars = trimmed.chars().collect::<Vec<_>>();
    chars
        .windows(2)
        .any(|window| window[0].is_lowercase() && window[1].is_uppercase())
}

fn strip_leading_punctuation(word: &str) -> &str {
    word.trim_start_matches(['(', '[', '{', '"', '\''])
}

fn capitalize_sentences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for c in text.chars() {
        if start && c.is_alphabetic() {
            out.extend(c.to_uppercase());
            start = false;
        } else {
            out.push(c);
            if matches!(c, '.' | '!' | '?') {
                start = true;
            } else if !c.is_whitespace() {
                start = false;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> Value {
        json!({"messages": [{"role": "user", "content": text}]})
    }

    fn compress(policy: Compression, body: &Value) -> Value {
        apply(policy, body, &CompressionConfig::default()).0
    }

    fn text_of(body: &Value) -> String {
        body["messages"][0]["content"].as_str().unwrap().to_owned()
    }

    #[test]
    fn negations_modality_and_paths_survive() {
        let input = "Do not delete the files, only move them to /tmp/x.";
        let output = text_of(&compress(Compression::Caveman, &body(input)));
        assert!(output.contains("not"), "{output}");
        assert!(output.contains("only"), "{output}");
        assert!(output.contains("/tmp/x"), "{output}");
    }

    #[test]
    fn fenced_code_is_byte_identical() {
        let code = "```rust\nfn main() { let the_file = \"the a an\"; }\n```";
        let input = format!("Please keep this block exactly as written.\n\n{code}\n\nThanks.");
        let output = text_of(&compress(Compression::Caveman, &body(&input)));
        assert!(output.contains(code), "{output}");
    }

    #[test]
    fn json_and_tool_schemas_are_byte_identical() {
        let schema =
            r#"{"type":"object","properties":{"the":{"type":"string"}},"required":["the"]}"#;
        let input = format!("Please use this schema {schema} and only this schema.");
        let output = text_of(&compress(Compression::Caveman, &body(&input)));
        assert!(output.contains(schema), "{output}");
    }

    #[test]
    fn tool_definitions_tool_messages_and_arguments_are_untouched() {
        let input = json!({
            "messages": [
                {"role": "user", "content": "Please call the tool."},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_time", "arguments": "{\"the\":\"a an\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "the a an 12:00"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_time",
                    "description": "the the a an",
                    "parameters": {"type": "object", "properties": {"the": {"type": "string"}}}
                }
            }]
        });
        let output = compress(Compression::Caveman, &input);
        assert_eq!(output["tools"], input["tools"]);
        assert_eq!(output["messages"][1], input["messages"][1]);
        assert_eq!(output["messages"][2], input["messages"][2]);
    }

    #[test]
    fn urls_identifiers_dates_and_versions_survive() {
        let input = "Please check snake_case_id, camelCaseId, kebab-case-id, v1.2.3, 2026-12-07 and https://example.com/a/b?c=d.";
        let output = text_of(&compress(Compression::Caveman, &body(input)));
        for needle in [
            "snake_case_id",
            "camelCaseId",
            "kebab-case-id",
            "v1.2.3",
            "2026-12-07",
            "https://example.com/a/b?c=d",
        ] {
            assert!(output.contains(needle), "{needle} missing from {output}");
        }
    }

    #[test]
    fn fixture_corpus_reports_before_after_saved() {
        let fixtures = [
            (
                "verbose-request",
                "Please could you make sure that the file is moved to the folder. I would like you to check that the tests are not failing. Do not delete the file, only move it to /tmp/x. The user wants the report to be ready before the end of the day.",
            ),
            (
                "code-heavy",
                "```rust\nfn main() { let the_file = 1; }\n```\n```json\n{\"the\":\"a an\"}\n```\n```python\nprint(1)\n```",
            ),
            (
                "json-heavy",
                r#"{"the":{"a":{"an":1}},"only":true,"not":false,"path":"/tmp/x","version":"v1.2.3"}"#,
            ),
            (
                "mixed-instruction",
                "Before you run the tests, please open the file at /tmp/x and confirm that the value is not 3.",
            ),
            (
                "already-terse",
                "Run tests. Fix failures. Do not touch code.",
            ),
            (
                "quoted-and-code",
                "Please keep `the a an` and \"the a an\" exactly as they are; only the prose changes.",
            ),
        ];
        for (name, text) in fixtures {
            let input = body(text);
            let (output, report) =
                apply(Compression::Caveman, &input, &CompressionConfig::default());
            assert!(
                estimate_tokens(&output) <= estimate_tokens(&input),
                "{name} grew"
            );
            eprintln!(
                "{name}: before={} after={} saved={}% applied={}",
                report.before,
                report.after,
                report.saved_percent(),
                report.applied
            );
        }
    }

    #[test]
    fn mostly_code_is_sent_uncompressed() {
        let code = "```rust\nlet the_a_an = 1; // the a an\n```";
        let input = format!("{code}\n{code}\n{code}");
        let original = body(&input);
        let (output, report) = apply(
            Compression::Caveman,
            &original,
            &CompressionConfig::default(),
        );
        assert_eq!(output, original, "below min_saving must send the original");
        assert!(!report.applied);
    }

    #[test]
    fn never_longer_than_input() {
        let fixtures = [
            "Please could you make sure that the file is moved to the folder.",
            "I would like you to check that the tests are not failing.",
            "The quick brown fox. The lazy dog! It's fine?",
            "Do not touch the system prompt or the tool definitions.",
            "a an the a an the a an the",
            "",
        ];
        for fixture in fixtures {
            let input = body(fixture);
            let output = compress(Compression::Caveman, &input);
            assert!(
                estimate_tokens(&output) <= estimate_tokens(&input),
                "compressed longer for {fixture:?}"
            );
        }
    }

    #[test]
    fn system_messages_are_untouched_by_default() {
        let input = json!({"messages": [
            {"role": "system", "content": "Please always use the the the tools."},
            {"role": "user", "content": "Please move the file."}
        ]});
        let output = compress(Compression::Caveman, &input);
        assert_eq!(
            output["messages"][0]["content"],
            json!("Please always use the the the tools.")
        );

        let config = CompressionConfig {
            compress_system: true,
            ..CompressionConfig::default()
        };
        let (output, _) = apply(Compression::Caveman, &input, &config);
        assert_ne!(
            output["messages"][0]["content"],
            json!("Please always use the the the tools.")
        );
    }

    #[test]
    fn terse_appends_one_directive_and_is_idempotent() {
        let input = body("hello");
        let (once, _) = apply(Compression::Terse, &input, &CompressionConfig::default());
        let (twice, _) = apply(Compression::Terse, &once, &CompressionConfig::default());
        assert_eq!(once, twice);
        let system = twice["messages"][0]["content"].as_str().unwrap();
        assert_eq!(
            system.matches(DEFAULT_TERSE_DIRECTIVE).count(),
            1,
            "{system}"
        );
        assert_eq!(twice["messages"][1]["content"], json!("hello"));
    }

    #[test]
    fn disabled_suppresses_every_policy() {
        let input = body("Please move the file to the folder.");
        let config = CompressionConfig {
            enabled: false,
            ..CompressionConfig::default()
        };
        for policy in [
            Compression::Caveman,
            Compression::Terse,
            Compression::CavemanTerse,
        ] {
            let (output, report) = apply(policy, &input, &config);
            assert_eq!(output, input);
            assert!(report.suppressed);
            assert!(report.decision_term().starts_with("off source="));
        }
    }
}

//! Curated quality: a property of the model family, versioned with the code.
//!
//! Reliability, latency and headroom are learned per endpoint and live in
//! [`crate::state`]. Family quality is deliberately *not* learned (ADR-005):
//! a curated number is reviewable in a diff and explains itself in one line.
//!
//! M11 adds three deliberately explainable refinements on top of the family
//! table: explicit `[quality.models]` overrides, snapshot recency derived from
//! a date in the model id, and role tags (`search`, `reasoning`). Family alone
//! made every `gpt*` model score identically; those three refinements are what
//! let one family expose distinct, defensible scores.

use std::collections::HashMap;

/// Unknown families get this score. 0.55 is exactly `low`'s floor, so an
/// unknown family is "probably usable" rather than silently rejected.
pub const DEFAULT_UNKNOWN_QUALITY: f64 = 0.55;

/// The shipped curated set. Keys are lowercase substrings of model ids.
pub const DEFAULT_FAMILIES: &[(&str, f64)] = &[
    ("claude", 0.93),
    ("gpt", 0.92),
    ("gemini", 0.91),
    ("glm", 0.88),
    ("kimi", 0.87),
    ("grok", 0.86),
    ("deepseek", 0.84),
    ("qwen", 0.80),
    ("llama", 0.78),
    ("nemotron", 0.76),
    ("mistral", 0.75),
    ("gemma", 0.72),
];

/// Shipped per-model refinements. A longer exact or prefix key wins over a
/// shorter one, so `gpt-4o-mini` is not scored as `gpt-4o`. Dated variants not
/// listed here inherit their base score and then lose a little to recency.
pub const DEFAULT_MODELS: &[(&str, f64)] = &[
    ("gpt-4.1", 0.94),
    ("gpt-4.1-mini", 0.92),
    ("gpt-4.1-nano", 0.88),
    ("gpt-4o", 0.92),
    ("gpt-4o-mini", 0.87),
    ("gpt-4-turbo", 0.88),
    ("gpt-4", 0.86),
    ("gpt-3.5-turbo", 0.70),
];

/// Model id substrings that map onto a curated family.
const ALIASES: &[(&str, &str)] = &[
    ("mixtral", "mistral"),
    ("codestral", "mistral"),
    ("ministral", "mistral"),
    ("o1", "gpt"),
    ("o3", "gpt"),
    ("o4", "gpt"),
];

/// Fixed reference for snapshot age. Recency must be deterministic: using the
/// wall clock would make an identical request score differently tomorrow.
const RECENCY_REFERENCE_DATE: (i64, u32, u32) = (2026, 1, 1);
/// A dated snapshot loses at most this much quality, so old but proven models
/// remain usable rather than being pushed through the mode's floor.
const RECENCY_MAX_PENALTY: f64 = 0.15;
const RECENCY_PENALTY_PER_YEAR: f64 = 0.04;

/// What a model id says about how it should be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// A search-tuned variant: good at retrieval, not at arithmetic.
    Search,
    /// A model that is explicitly tuned for deliberative reasoning.
    Reasoning,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Reasoning => "reasoning",
        }
    }
}

/// The full quality evaluation, not just the final number. The routing
/// breakdown records this so an ordering can be explained without reading the
/// source.
#[derive(Debug, Clone)]
pub struct QualityScore {
    pub score: f64,
    pub family: Option<String>,
    /// Family (or configured override) score before recency.
    pub base: f64,
    /// Multiplicative recency factor in `(0, 1]`; 1 for an undated alias.
    pub recency: f64,
    pub role: Option<Role>,
}

#[derive(Debug, Clone)]
pub struct QualityTable {
    families: HashMap<String, f64>,
    models: HashMap<String, f64>,
    default: f64,
}

impl Default for QualityTable {
    fn default() -> Self {
        Self {
            families: DEFAULT_FAMILIES
                .iter()
                .map(|(family, score)| ((*family).to_owned(), *score))
                .collect(),
            models: DEFAULT_MODELS
                .iter()
                .map(|(model, score)| ((*model).to_owned(), *score))
                .collect(),
            default: DEFAULT_UNKNOWN_QUALITY,
        }
    }
}

impl QualityTable {
    /// Merge a configured `[quality]` table over the shipped defaults.
    /// `quality.default` overrides the unknown-family score.
    pub fn from_config(config: &HashMap<String, f64>) -> Self {
        Self::from_config_with_models(config, &HashMap::new())
    }

    /// Merge `[quality]` and `[quality.models]` over the shipped defaults.
    pub fn from_config_with_models(
        families: &HashMap<String, f64>,
        models: &HashMap<String, f64>,
    ) -> Self {
        let mut table = Self::default();
        for (key, score) in families {
            if key == "default" {
                if score.is_finite() && (0.0..=1.0).contains(score) {
                    table.default = *score;
                }
                continue;
            }
            if score.is_finite() && (0.0..=1.0).contains(score) {
                table.families.insert(key.to_lowercase(), *score);
            }
        }
        for (model, score) in models {
            if score.is_finite() && (0.0..=1.0).contains(score) {
                table.models.insert(model.to_lowercase(), *score);
            }
        }
        table
    }

    pub fn default_score(&self) -> f64 {
        self.default
    }

    /// The family that owns a model id, if any. Longest key wins so
    /// `nemotron` is not shadowed by a shorter accidental substring.
    pub fn family(&self, model_id: &str) -> Option<&str> {
        let haystack = model_id.to_ascii_lowercase();

        for (alias, family) in ALIASES {
            if haystack.contains(alias) && self.families.contains_key(*family) {
                return self
                    .families
                    .get_key_value(*family)
                    .map(|(key, _)| key.as_str());
            }
        }

        let mut keys = self.families.keys().collect::<Vec<_>>();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        keys.into_iter()
            .find(|key| haystack.contains(key.as_str()))
            .map(String::as_str)
    }

    /// The score and family label. Kept for callers that only need the number.
    pub fn score(&self, model_id: &str) -> (f64, Option<String>) {
        let evaluated = self.evaluate(model_id);
        (evaluated.score, evaluated.family)
    }

    /// Full evaluation with the inputs that explain the number.
    pub fn evaluate(&self, model_id: &str) -> QualityScore {
        let family = self.family(model_id).map(str::to_owned);
        let family_score = family
            .as_deref()
            .and_then(|family| self.families.get(family).copied())
            .unwrap_or(self.default);
        let (base, exact_override) = match self.model_override(model_id) {
            Some((score, exact)) => (score, exact),
            None => (family_score, false),
        };
        let recency = if exact_override {
            1.0
        } else {
            snapshot_recency(model_id)
        };
        QualityScore {
            score: (base * recency).clamp(0.0, 1.0),
            family,
            base,
            recency,
            role: role(model_id),
        }
    }

    /// A configured per-model score. Exact matches win; otherwise the longest
    /// prefix followed by a separator wins, so `gpt-4o-2025-04-14` can inherit
    /// an override for `gpt-4o` while `gpt-4o-mini` keeps its own entry.
    fn model_override(&self, model_id: &str) -> Option<(f64, bool)> {
        let lower = model_id.to_ascii_lowercase();
        let tail = lower.rsplit('/').next().unwrap_or(&lower).to_owned();
        let mut best: Option<(usize, bool, f64)> = None;
        for (key, score) in &self.models {
            let exact = lower == *key || tail == *key;
            let prefix = tail.starts_with(key.as_str())
                && tail
                    .as_bytes()
                    .get(key.len())
                    .is_some_and(|next| matches!(next, b'-' | b'_' | b':' | b'@'));
            if !exact && !prefix {
                continue;
            }
            let rank = (key.len(), exact, *score);
            if best.is_none_or(|current| (rank.0, rank.1) > (current.0, current.1)) {
                best = Some(rank);
            }
        }
        best.map(|(_, exact, score)| (score, exact))
    }
}

/// The role a model id advertises. Derived, never learned: this is a static
/// statement about the variant, not a claim about recent behaviour.
pub fn role(model_id: &str) -> Option<Role> {
    let lower = model_id.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    let search = tail
        .split(['-', '_', '.', ':', '/'])
        .any(|segment| segment == "search");
    if search {
        return Some(Role::Search);
    }
    if is_reasoning_id(tail) {
        return Some(Role::Reasoning);
    }
    None
}

/// Markers used for the `reasoning` role. Shared with the fast-class penalty so
/// the two never disagree about what "spends the budget thinking" means.
pub fn is_reasoning_id(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    [
        "reasoning",
        "reasoner",
        "thinking",
        "qwq",
        "o1",
        "o3",
        "o4",
        "/r1",
        "-r1",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Multiplicative recency for a dated snapshot. An id without a date is an
/// undated alias and therefore newer than every dated one (factor 1.0).
fn snapshot_recency(model_id: &str) -> f64 {
    let Some((year, month, day)) = snapshot_date(model_id) else {
        return 1.0;
    };
    let (ref_year, ref_month, ref_day) = RECENCY_REFERENCE_DATE;
    let age_days =
        days_from_civil(ref_year, ref_month, ref_day) - days_from_civil(year, month, day);
    // An undated alias is newer than any dated one, including a date at or
    // after the fixed reference.
    let age_days = age_days.max(1);
    let years = age_days as f64 / 365.25;
    1.0 - (years * RECENCY_PENALTY_PER_YEAR).clamp(0.0, RECENCY_MAX_PENALTY)
}

/// Find the first `YYYY-MM-DD` or `YYYYMMDD` in an id.
fn snapshot_date(model_id: &str) -> Option<(i64, u32, u32)> {
    let bytes = model_id.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(date) = parse_date_at(bytes, index) {
            return Some(date);
        }
        index += 1;
    }
    None
}

fn parse_date_at(bytes: &[u8], index: usize) -> Option<(i64, u32, u32)> {
    fn digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
        let slice = bytes.get(start..start + len)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    }

    let (year, month, day) =
        if bytes.get(index + 4) == Some(&b'-') && bytes.get(index + 7) == Some(&b'-') {
            (
                digits(bytes, index, 4)?,
                digits(bytes, index + 5, 2)?,
                digits(bytes, index + 8, 2)?,
            )
        } else if bytes
            .get(index..index + 8)
            .is_some_and(|slice| slice.iter().all(u8::is_ascii_digit))
        {
            (
                digits(bytes, index, 4)?,
                digits(bytes, index + 4, 2)?,
                digits(bytes, index + 6, 2)?,
            )
        } else {
            return None;
        };
    let (year, month, day) = (i64::from(year), month, day);
    if !(1900..=2200).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

/// Days since 1970-01-01. Howard Hinnant's civil-date algorithm.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day = i64::from(day);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_families_are_detected() {
        let table = QualityTable::default();
        assert_eq!(
            table
                .score("openrouter/anthropic/claude-sonnet-4")
                .1
                .as_deref(),
            Some("claude")
        );
        assert_eq!(table.score("gpt-4.1-mini").0, 0.92);
        assert_eq!(table.score("Qwen/Qwen3-32B").1.as_deref(), Some("qwen"));
        assert_eq!(table.score("meta-llama-3.3-70b").0, 0.78);
        assert_eq!(table.score("mixtral-8x7b").1.as_deref(), Some("mistral"));
        assert_eq!(table.score("deepseek-chat").0, 0.84);
        assert_eq!(table.score("gemma-3-27b").0, 0.72);
    }

    #[test]
    fn unknown_family_gets_the_default_and_no_label() {
        let table = QualityTable::default();
        let (score, family) = table.score("acme/mystery-model");
        assert_eq!(score, DEFAULT_UNKNOWN_QUALITY);
        assert!(family.is_none());
    }

    #[test]
    fn configured_values_override_defaults_and_the_unknown_default() {
        let mut config = HashMap::new();
        config.insert("claude".to_owned(), 0.99);
        config.insert("default".to_owned(), 0.61);
        let table = QualityTable::from_config(&config);
        assert_eq!(table.score("claude-3").0, 0.99);
        assert_eq!(table.score("mystery").0, 0.61);
    }

    #[test]
    fn per_model_overrides_rank_a_variant_above_or_below_its_family() {
        let mut models = HashMap::new();
        models.insert("gpt-4o-2025-04-14".to_owned(), 0.99);
        let table = QualityTable::from_config_with_models(&HashMap::new(), &models);
        assert_eq!(table.score("gpt-4o-2025-04-14").0, 0.99);
        assert_eq!(table.score("gpt-4o").0, 0.92);
    }

    #[test]
    fn a_dated_snapshot_ranks_below_an_undated_alias_and_a_newer_snapshot() {
        let table = QualityTable::default();
        let undated = table.score("gpt-4o").0;
        let newer = table.score("gpt-4o-2025-04-14").0;
        let older = table.score("gpt-4o-2024-05-13").0;
        assert!(undated > newer, "{undated} > {newer}");
        assert!(newer > older, "{newer} > {older}");
        assert_eq!(table.evaluate("gpt-4o").recency, 1.0);
        assert!(table.evaluate("gpt-4o-2024-05-13").recency < 1.0);
    }

    #[test]
    fn roles_are_derived_from_the_id() {
        assert_eq!(role("gpt-4o-search-preview"), Some(Role::Search));
        assert_eq!(role("deepseek-reasoner"), Some(Role::Reasoning));
        assert_eq!(role("gpt-4o"), None);
    }
}

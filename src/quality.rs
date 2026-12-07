//! Curated quality: a property of the model family, versioned with the code.
//!
//! Reliability, latency and headroom are learned per endpoint and live in
//! [`crate::state`]. Family quality is deliberately *not* learned (ADR-005):
//! a curated number is reviewable in a diff and explains itself in one line.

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

/// Model id substrings that map onto a curated family.
const ALIASES: &[(&str, &str)] = &[
    ("mixtral", "mistral"),
    ("codestral", "mistral"),
    ("ministral", "mistral"),
    ("o1", "gpt"),
    ("o3", "gpt"),
    ("o4", "gpt"),
];

#[derive(Debug, Clone)]
pub struct QualityTable {
    families: HashMap<String, f64>,
    default: f64,
}

impl Default for QualityTable {
    fn default() -> Self {
        Self {
            families: DEFAULT_FAMILIES
                .iter()
                .map(|(family, score)| ((*family).to_owned(), *score))
                .collect(),
            default: DEFAULT_UNKNOWN_QUALITY,
        }
    }
}

impl QualityTable {
    /// Merge a configured `[quality]` table over the shipped defaults.
    /// `quality.default` overrides the unknown-family score.
    pub fn from_config(config: &HashMap<String, f64>) -> Self {
        let mut table = Self::default();
        for (key, score) in config {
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

    pub fn score(&self, model_id: &str) -> (f64, Option<String>) {
        match self.family(model_id) {
            Some(family) => (
                self.families.get(family).copied().unwrap_or(self.default),
                Some(family.to_owned()),
            ),
            None => (self.default, None),
        }
    }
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
}

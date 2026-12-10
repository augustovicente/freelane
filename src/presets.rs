//! Presets are data, not code paths.
//!
//! A preset pre-fills the four declarative axes. Any field can be overridden by
//! the user's provider block, and a provider that is not listed here works
//! exactly the same way with an explicit block.

use crate::pricing::PricePreference;

/// How a preset authenticates. The env name is only a default reference; the
/// user may replace it with `key = "keychain:..."`.
#[derive(Debug, Clone, Copy)]
pub enum PresetAuth {
    None,
    /// `Authorization: Bearer <env value>`.
    Env(&'static str),
    /// A provider-specific header, for vendors that do not read
    /// `Authorization` (OpenCode Zen reads `x-api-key`).
    Header {
        header: &'static str,
        env: &'static str,
    },
    GitHubCopilot,
}

#[derive(Debug, Clone, Copy)]
pub enum PresetFree {
    PricingZero,
    All,
    Allow(&'static [&'static str]),
    None,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PresetLimits {
    pub rpm: Option<u32>,
    pub rpd: Option<u32>,
    pub monthly: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
pub struct Preset {
    pub name: &'static str,
    pub base_url: &'static str,
    pub auth: PresetAuth,
    pub free: PresetFree,
    pub limits: PresetLimits,
    pub pricing: PricePreference,
    /// Zero price per token, but a finite allowance. Only Copilot sets this.
    pub metered: bool,
    /// M0 quirks live next to the value that needs them.
    pub notes: &'static str,
}

const NO_LIMITS: PresetLimits = PresetLimits {
    rpm: None,
    rpd: None,
    monthly: None,
};

const fn limits(rpm: u32, rpd: u32) -> PresetLimits {
    PresetLimits {
        rpm: Some(rpm),
        rpd: Some(rpd),
        monthly: None,
    }
}

/// All known presets. Adding one is adding an entry here, not a code path.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "openrouter",
        base_url: "https://openrouter.ai/api/v1",
        auth: PresetAuth::Env("OPENROUTER_API_KEY"),
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(20, 50),
        metered: false,
        notes: "widest free pool; /models is public so sync costs nothing",
    },
    Preset {
        name: "opencode",
        base_url: "https://opencode.ai/zen/v1",
        auth: PresetAuth::Header {
            header: "x-api-key",
            env: "OPENCODE_API_KEY",
        },
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(20, 100),
        metered: false,
        notes: "Zen reads x-api-key, not Authorization; /models prices are nested per Mtok; \
                promotions rotate out without notice; 402 means evict, do not retry",
    },
    Preset {
        name: "opencode-go",
        base_url: "https://opencode.ai/zen/v1",
        auth: PresetAuth::Header {
            header: "x-api-key",
            env: "OPENCODE_API_KEY",
        },
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(20, 100),
        metered: false,
        notes: "same endpoint and x-api-key header as opencode; plan windows differ",
    },
    Preset {
        name: "copilot",
        base_url: "https://api.githubcopilot.com",
        auth: PresetAuth::GitHubCopilot,
        // The account's monthly allowance covers every model the exchange
        // leaves enabled; disabled policy entries never reach the catalog.
        free: PresetFree::All,
        pricing: PricePreference::Provider,
        limits: PresetLimits {
            rpm: None,
            rpd: None,
            monthly: None,
        },
        // Verified 2026-12-07: /user reports the account host; individual
        // accounts use api.individual.githubcopilot.com and answer /models
        // with `Authorization: Bearer <github oauth token>`.
        metered: true,
        notes: "monthly allowance, not a rate limit; token refresh 5 min before expiry",
    },
    Preset {
        name: "apple",
        base_url: "http://127.0.0.1:8790/v1",
        auth: PresetAuth::None,
        free: PresetFree::All,
        pricing: PricePreference::AllFree,
        limits: NO_LIMITS,
        metered: false,
        notes: "on-device floor: 3800-token context, no tools, no vision; needs lanemux-apple",
    },
    Preset {
        name: "groq",
        base_url: "https://api.groq.com/openai/v1",
        auth: PresetAuth::Env("GROQ_API_KEY"),
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(30, 1_000),
        metered: false,
        notes: "very fast; free tier is per-model",
    },
    Preset {
        name: "cerebras",
        base_url: "https://api.cerebras.ai/v1",
        auth: PresetAuth::Env("CEREBRAS_API_KEY"),
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(30, 1_000),
        metered: false,
        notes: "fast",
    },
    Preset {
        name: "together",
        base_url: "https://api.together.xyz/v1",
        auth: PresetAuth::Env("TOGETHER_API_KEY"),
        free: PresetFree::Allow(&[]),
        pricing: PricePreference::Provider,
        limits: limits(20, 50),
        metered: false,
        notes: "free list is explicit; list the models you can use",
    },
    Preset {
        name: "mistral",
        base_url: "https://api.mistral.ai/v1",
        auth: PresetAuth::Env("MISTRAL_API_KEY"),
        free: PresetFree::Allow(&[]),
        pricing: PricePreference::Provider,
        limits: limits(20, 50),
        metered: false,
        notes: "free list is explicit",
    },
    Preset {
        name: "deepseek",
        base_url: "https://api.deepseek.com/v1",
        auth: PresetAuth::Env("DEEPSEEK_API_KEY"),
        free: PresetFree::Allow(&[]),
        pricing: PricePreference::Provider,
        limits: limits(20, 50),
        metered: false,
        notes: "free list is explicit",
    },
    Preset {
        name: "gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        auth: PresetAuth::Env("GEMINI_API_KEY"),
        free: PresetFree::PricingZero,
        pricing: PricePreference::Provider,
        limits: limits(15, 1_000),
        metered: false,
        notes: "OpenAI-compatible path; pricing metadata varies by model",
    },
    Preset {
        name: "ollama",
        base_url: "http://127.0.0.1:11434/v1",
        auth: PresetAuth::None,
        free: PresetFree::All,
        pricing: PricePreference::AllFree,
        limits: NO_LIMITS,
        metered: false,
        notes: "auto-detected local runtime",
    },
    Preset {
        name: "lmstudio",
        base_url: "http://127.0.0.1:1234/v1",
        auth: PresetAuth::None,
        free: PresetFree::All,
        pricing: PricePreference::AllFree,
        limits: NO_LIMITS,
        metered: false,
        notes: "auto-detected local runtime",
    },
    Preset {
        name: "vllm",
        base_url: "http://127.0.0.1:8000/v1",
        auth: PresetAuth::None,
        free: PresetFree::All,
        pricing: PricePreference::AllFree,
        limits: NO_LIMITS,
        metered: false,
        notes: "auto-detected local runtime",
    },
    Preset {
        name: "llamacpp",
        base_url: "http://127.0.0.1:8080/v1",
        auth: PresetAuth::None,
        free: PresetFree::All,
        pricing: PricePreference::AllFree,
        limits: NO_LIMITS,
        metered: false,
        notes: "auto-detected local runtime",
    },
];

pub fn get(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    PRESETS.iter().map(|preset| preset.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_documented_preset_exists() {
        let mut names = PRESETS.iter().map(|preset| preset.name).collect::<Vec<_>>();
        names.sort_unstable();
        let expected = [
            "apple",
            "cerebras",
            "copilot",
            "deepseek",
            "gemini",
            "groq",
            "llamacpp",
            "lmstudio",
            "mistral",
            "ollama",
            "opencode",
            "opencode-go",
            "openrouter",
            "together",
            "vllm",
        ];
        assert_eq!(names, expected);
    }

    #[test]
    fn presets_have_urls_and_names() {
        for preset in PRESETS {
            assert!(!preset.name.is_empty());
            assert!(!preset.base_url.is_empty());
            assert!(!preset.notes.is_empty());
        }
    }
}

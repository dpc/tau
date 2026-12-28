//! Shared typed OpenAI prompt-cache controls for generic providers.

use serde::de::{Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize};

/// Tau-owned prompt-cache key namespace selected for an OpenAI-compatible
/// route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiPromptCacheKey {
    /// Derive a stable key from the durable Tau agent identifier.
    Agent,
}

/// Exact OpenAI prompt-cache controls for one route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct OpenAiPromptCache<B> {
    /// Tau-owned namespace used to derive the stable cache key.
    pub key: OpenAiPromptCacheKey,
    /// Independent cache mode, lifetime, and boundary controls.
    pub options: OpenAiPromptCacheOptions<B>,
}

/// Typed OpenAI prompt-cache options for a route.
///
/// The representation makes implicit and explicit selection disjoint: implicit
/// options cannot carry a Tau boundary, and explicit options always carry one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OpenAiPromptCacheOptions<B> {
    /// Let OpenAI select an automatic breakpoint without a Tau content marker.
    Implicit {
        /// Current OpenAI cache lifetime.
        ttl: OpenAiPromptCacheTtl,
    },
    /// Mark a route-specific Tau breakpoint and disable implicit selection.
    Explicit {
        /// Current OpenAI cache lifetime.
        ttl: OpenAiPromptCacheTtl,
        /// Tau-owned breakpoint required for explicit selection.
        boundary: B,
    },
}

/// Public OpenAI cache breakpoint selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiPromptCacheMode {
    /// Let OpenAI select an automatic breakpoint without a Tau content marker.
    Implicit,
    /// Mark a route-specific Tau breakpoint and disable implicit selection.
    Explicit,
}

/// OpenAI's currently supported public cache lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OpenAiPromptCacheTtl {
    /// Request OpenAI's 30-minute public cache lifetime.
    #[serde(rename = "30m")]
    Minutes30,
}

/// Permissive serialized cache shape decoded before migration validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnvalidatedOpenAiPromptCache<B> {
    /// Tau-owned namespace parsed before cache-option validation.
    key: OpenAiPromptCacheKey,
    /// Retired public request control parsed only to report migration guidance.
    #[serde(default)]
    retention: RetiredRetention,
    /// Required independent cache options.
    #[serde(default = "Option::default")]
    options: Option<OpenAiPromptCacheOptions<B>>,
}

impl<'de, B: Deserialize<'de>> Deserialize<'de> for OpenAiPromptCache<B> {
    /// Reject retired retention and incomplete cache controls.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = UnvalidatedOpenAiPromptCache::deserialize(deserializer)?;
        if matches!(raw.retention, RetiredRetention::Present) {
            return Err(D::Error::custom(
                "openai_prompt_cache.retention is retired; use `options` with `mode` and `ttl` instead; \
                 legacy prompt_cache_retention `24h` is not equivalent to the new `30m` TTL",
            ));
        }
        let options = raw.options.ok_or_else(|| {
            D::Error::custom("openai_prompt_cache requires `options` with `mode` and `ttl`")
        })?;
        Ok(Self {
            key: raw.key,
            options,
        })
    }
}

/// Tracks whether a retired `retention` member was present, including `null`.
#[derive(Default)]
enum RetiredRetention {
    /// The profile omitted the retired member.
    #[default]
    Absent,
    /// The profile supplied the retired member with any value.
    Present,
}

impl<'de> Deserialize<'de> for RetiredRetention {
    /// Consume a retired member solely to produce deterministic migration
    /// advice.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self::Present)
    }
}

impl<'de, B: Deserialize<'de>> Deserialize<'de> for OpenAiPromptCacheOptions<B> {
    /// Require a Tau boundary exactly when explicit mode selects one.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct UnvalidatedOpenAiPromptCacheOptions<B> {
            /// Requested automatic or explicit breakpoint selection.
            mode: OpenAiPromptCacheMode,
            /// Requested cache lifetime.
            ttl: OpenAiPromptCacheTtl,
            /// Optional boundary validated against the requested mode.
            #[serde(default = "Option::default")]
            boundary: Option<B>,
        }

        let raw = UnvalidatedOpenAiPromptCacheOptions::deserialize(deserializer)?;
        match (raw.mode, raw.boundary) {
            (OpenAiPromptCacheMode::Implicit, None) => Ok(Self::Implicit { ttl: raw.ttl }),
            (OpenAiPromptCacheMode::Explicit, Some(boundary)) => Ok(Self::Explicit {
                ttl: raw.ttl,
                boundary,
            }),
            (OpenAiPromptCacheMode::Implicit, Some(_)) => Err(D::Error::custom(
                "openai_prompt_cache.options.boundary requires `mode: explicit`",
            )),
            (OpenAiPromptCacheMode::Explicit, None) => Err(D::Error::custom(
                "openai_prompt_cache.options.mode `explicit` requires `boundary`",
            )),
        }
    }
}

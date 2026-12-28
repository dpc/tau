//! Typed OpenAI prompt-cache profile controls for public Responses routes.

use serde::{Deserialize, Serialize};
pub use shared::{OpenAiPromptCacheMode, OpenAiPromptCacheTtl};

use crate::openai_prompt_cache as shared;

/// OpenAI prompt-cache controls for public Responses.
pub type OpenAiPromptCache = shared::OpenAiPromptCache<OpenAiPromptCacheBoundary>;

/// OpenAI prompt-cache options for public Responses.
pub type OpenAiPromptCacheOptions = shared::OpenAiPromptCacheOptions<OpenAiPromptCacheBoundary>;

/// Explicit Responses boundary which leaves top-level instructions unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiPromptCacheBoundary {
    /// Mark the earliest Tau-constructed non-assistant input-text block.
    FirstInputText,
}

//! Typed OpenAI prompt-cache profile controls for Chat Completions routes.

use serde::{Deserialize, Serialize};
pub use shared::{OpenAiPromptCacheMode, OpenAiPromptCacheTtl};

use crate::openai_prompt_cache as shared;

/// OpenAI prompt-cache controls for Chat Completions.
pub type OpenAiPromptCache = shared::OpenAiPromptCache<OpenAiPromptCacheBoundary>;

/// OpenAI prompt-cache options for Chat Completions.
pub type OpenAiPromptCacheOptions = shared::OpenAiPromptCacheOptions<OpenAiPromptCacheBoundary>;

/// Stable prompt boundary supported by the Chat Completions lowering.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiPromptCacheBoundary {
    /// Mark the end of the system prompt and leave the transcript suffix
    /// unmarked.
    SystemPrompt,
}

//! User configuration loading.
//!
//! The crate's layering and validation boundaries are summarized in
//! `ARCH-tau-config`.
//!
//! Settings live in `~/.config/tau/` as YAML: `cli.yaml` and
//! `harness.yaml`, each with an optional `*.d/*.yaml` drop-in directory
//! for layered overrides. See
//! [`settings`] for the schema and loader entry points.
//!
//! Resolved-harness types and the user-vs-builtin extension resolver
//! live in `tau-harness` — this crate just owns the on-disk schema.

pub mod atomic;
pub mod chatgpt_responses_settings;
pub mod inter_session_policy;
pub mod paths;
pub mod provider_aliases;
pub mod provider_debug_capture;
pub mod provider_profile_inheritance;
pub mod provider_settings;
pub mod provider_usage_hint;
pub mod secret_sources;
pub mod settings;
pub mod trace_policy;
mod web_tools;

pub use web_tools::{
    LogicalWebToolPolicy, WebSearchAccess, WebToolCandidate, WebToolUnavailablePolicy,
    WebToolsPolicy,
};

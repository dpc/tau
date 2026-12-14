//! ChatGPT profile controls and their startup-only diagnostic projection.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use tau_proto::ProviderName;
use tau_provider::cache_diagnostic::CacheDiagnostics;

use super::{BuiltinProviderProfile, BuiltinProviderProfiles, CodexMode, OpenAiAuth};

/// ChatGPT/Codex provider profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptProfile {
    /// Ordinary inference application-message idle limit, in positive seconds.
    /// Captured with the immutable startup settings; control frames do not
    /// renew it.
    #[serde(
        default = "default_application_idle_timeout_secs",
        skip_serializing_if = "is_default_application_idle_timeout"
    )]
    pub application_idle_timeout_secs: NonZeroU32,
    /// Startup-frozen scalar cache diagnostics; exact captures are independent.
    #[serde(default, skip_serializing_if = "CacheDiagnostics::is_metadata")]
    pub cache_diagnostics: CacheDiagnostics,
    /// OAuth credentials used for ChatGPT/Codex Responses calls.
    #[serde(default)]
    pub auth: OpenAiAuth,
    /// Runtime-only surface request, derived from the harness at Configure.
    #[serde(skip)]
    pub(crate) responses: CodexMode,
    /// Enables the provider-owned, prompt-only image tool for this account.
    /// Startup declaration alone never dispatches a generation request.
    #[serde(default = "default_image_generation", skip_serializing_if = "is_true")]
    pub image_generation: bool,
}

impl Default for ChatGptProfile {
    fn default() -> Self {
        Self {
            application_idle_timeout_secs: default_application_idle_timeout_secs(),
            cache_diagnostics: CacheDiagnostics::default(),
            auth: OpenAiAuth::default(),
            responses: Default::default(),
            image_generation: default_image_generation(),
        }
    }
}

/// Preserve the historical five-minute ordinary inference idle deadline.
fn default_application_idle_timeout_secs() -> NonZeroU32 {
    NonZeroU32::new(300).expect("positive default timeout")
}

/// Keep existing profiles' canonical serialization unchanged at the default.
fn is_default_application_idle_timeout(seconds: &NonZeroU32) -> bool {
    *seconds == default_application_idle_timeout_secs()
}

impl ChatGptProfile {
    /// Return the requested surface; the adapter checks model support.
    pub(crate) fn responses_mode(&self) -> CodexMode {
        self.responses
    }

    /// Replace test credentials without altering startup profile controls.
    #[cfg(test)]
    pub(crate) fn replace_auth(&mut self, refreshed: OpenAiAuth) {
        self.auth = refreshed;
    }
}

const fn default_image_generation() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl BuiltinProviderProfiles {
    /// Apply the harness's startup choice uniformly, including credential
    /// reloads.
    pub(crate) fn apply_responses_mode(&mut self, mode: CodexMode) {
        for profile in self.providers.values_mut() {
            match profile {
                BuiltinProviderProfile::Chatgpt(profile) => profile.responses = mode,
                BuiltinProviderProfile::ForwardedChatgpt(profile) => profile.responses = mode,
                _ => {}
            }
        }
    }

    /// Project only supported adapters' immutable startup metadata settings.
    pub(crate) fn startup_cache_diagnostics(&self) -> BTreeMap<ProviderName, CacheDiagnostics> {
        self.providers
            .iter()
            .filter_map(|(name, profile)| match profile {
                BuiltinProviderProfile::Chatgpt(profile) => {
                    Some((name.clone(), profile.cache_diagnostics))
                }
                _ => None,
            })
            .collect()
    }
}

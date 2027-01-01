//! ChatGPT profile controls and their startup-only diagnostic projection.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use tau_config::settings::{Codemode, CodemodePolicy};
use tau_proto::{ModelId, ProviderModelInfo, ProviderName};
use tau_provider::cache_diagnostic::CacheDiagnostics;

use super::{BuiltinProviderProfile, BuiltinProviderProfiles, CodexMode, OpenAiAuth};

/// Request Lite only on exclusive routes. The adapter still gates eligibility.
pub(super) fn requested_mode(
    policy: &CodemodePolicy,
    provider: &ProviderName,
    model: &str,
) -> CodexMode {
    if policy.select(Some((provider.as_str(), model))) == Codemode::ExecOnly {
        CodexMode::LiteCompatibility
    } else {
        CodexMode::Standard
    }
}

/// ChatGPT/Codex provider profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptProfile {
    /// Use native compaction unless the profile explicitly opts out.
    #[serde(
        default = "crate::chatgpt_profile::enabled",
        skip_serializing_if = "crate::chatgpt_profile::is_true"
    )]
    pub native_compaction: bool,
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
    pub(crate) codemode: CodemodePolicy,
    /// Enables the provider-owned, prompt-only image tool for this account.
    /// Startup declaration alone never dispatches a generation request.
    #[serde(default = "enabled", skip_serializing_if = "is_true")]
    pub image_generation: bool,
}

impl Default for ChatGptProfile {
    fn default() -> Self {
        Self {
            application_idle_timeout_secs: default_application_idle_timeout_secs(),
            cache_diagnostics: CacheDiagnostics::default(),
            auth: OpenAiAuth::default(),
            codemode: Default::default(),
            image_generation: enabled(),
            native_compaction: enabled(),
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
    pub(crate) fn responses_mode(&self, model: &ModelId) -> CodexMode {
        requested_mode(&self.codemode, &model.provider, model.model.as_str())
    }

    /// Publish the same per-route negotiation used by prompt and compact
    /// workers.
    pub(crate) fn catalog(&self, provider: &ProviderName) -> Vec<ProviderModelInfo> {
        let mut models =
            tau_provider_codex::models_for_provider_modes(provider, self.native_compaction, |id| {
                requested_mode(&self.codemode, provider, id)
            });
        for model in &mut models {
            if tau_provider_codex::supports_lite(model.id.model.as_str())
                && self.responses_mode(&model.id).is_lite_compatibility()
            {
                model.tags.push(tau_proto::ModelTag::new(
                    tau_proto::StandaloneSearch::MODEL_TAG,
                ));
            }
        }
        models
    }

    /// Replace test credentials without altering startup profile controls.
    #[cfg(test)]
    pub(crate) fn replace_auth(&mut self, refreshed: OpenAiAuth) {
        self.auth = refreshed;
    }
}

pub(super) const fn enabled() -> bool {
    true
}

pub(super) fn is_true(value: &bool) -> bool {
    *value
}

impl BuiltinProviderProfiles {
    /// Apply the harness's startup choice uniformly, including credential
    /// reloads.
    pub(crate) fn apply_codemode(&mut self, policy: &CodemodePolicy) {
        for profile in self.providers.values_mut() {
            match profile {
                BuiltinProviderProfile::Chatgpt(profile) => profile.codemode = policy.clone(),
                BuiltinProviderProfile::ForwardedChatgpt(profile) => {
                    profile.codemode = policy.clone()
                }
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

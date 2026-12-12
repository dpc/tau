//! Keyless client of a shell-projected standard Responses service.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tau_proto::{ModelId, ModelName, ProviderModelInfo, ProviderName};
use tau_provider_codex::ResolvedConfig;

/// The Unix path pins one registration. The base selects only a usage scope.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardedChatGpt {
    /// Local HTTP upgrade origin, with optional scoped prefix.
    base_url: String,
    /// Exclusive transport, including on connection failure.
    unix_socket: PathBuf,
    /// Exact subset of standard ChatGPT wire IDs.
    models: Vec<ModelName>,
}

impl ForwardedChatGpt {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        let valid_scope = self
            .base_url
            .strip_prefix("http://localhost/scopes/")
            .and_then(|base| base.strip_suffix("/v1"))
            .is_some_and(|id| {
                (1..=128).contains(&id.len())
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if !cfg!(unix)
            || !self.unix_socket.is_absolute()
            || self.unix_socket.as_os_str().as_encoded_bytes().contains(&0)
            || !(self.base_url == "http://localhost/v1" || valid_scope)
            || self.models.is_empty()
            || self.models.len() != self.catalog(&ProviderName::new("forwarded")).len()
        {
            return Err("invalid forwarded ChatGPT profile");
        }
        Ok(())
    }

    pub(super) fn catalog(&self, provider: &ProviderName) -> Vec<ProviderModelInfo> {
        tau_provider_codex::models_for_provider(provider)
            .into_iter()
            .filter(|info| self.models.contains(&info.id.model))
            .map(|mut info| {
                info.hosted_tool_capabilities.clear();
                info
            })
            .collect()
    }

    pub(super) fn config(&self, model: &ModelId) -> Option<ResolvedConfig> {
        self.models.contains(&model.model).then(|| {
            tau_provider_codex::forwarded_config(
                model,
                self.base_url.clone(),
                self.unix_socket.clone(),
            )
        })
    }
}

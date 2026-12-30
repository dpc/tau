//! Account-alias admission under `REQ-best-effort-provider-switching`.

use tau_config::provider_profile_inheritance::{ProfileInheritanceError, resolve_provider_profile};
use tau_config::settings::BuiltinComponentIdentity;

use super::*;

/// Projection of already validated built-in settings, not profile validation.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PrivateProfile {
    /// Only private ChatGPT accounts can share opaque replay.
    Chatgpt,
}

impl Harness {
    /// Additional exact producing models allowed to replay into this route.
    ///
    /// Only aliases owned by the same configured Tau built-in provider instance
    /// qualify. Current frozen settings interpret historical model IDs;
    /// journals do not record historical profile settings. This permits an
    /// attempt, not a promise that the remote account accepts the original
    /// opaque bytes.
    pub(super) fn compatible_provider_replay_sources(
        &self,
        destination: &ModelId,
    ) -> HashSet<ModelId> {
        use std::borrow::Cow;

        let Some(connection) = self.provider_runtime.model_routes.get(destination) else {
            return HashSet::new();
        };
        if self.unique_provider_model_publisher(destination) != Some(connection) {
            return HashSet::new();
        }
        let Some(extension) = self.extensions.entries.get(connection) else {
            return HashSet::new();
        };
        if extension
            .supervised_config
            .as_ref()
            .and_then(|config| config.component)
            != Some(BuiltinComponentIdentity::Provider)
        {
            return HashSet::new();
        }
        let Some(settings) = self
            .config
            .provider_settings_snapshots
            .get(extension.name.as_str())
        else {
            return HashSet::new();
        };
        // Only for the verified private adapter below, parallel-call support
        // is exactly the Standard/Lite discriminator (Codex model_info).
        // Compare published surfaces, not requested modes: ineligible models
        // stay Standard even when an account selects exclusive code mode.
        let Some(target) = self.provider_runtime.model_info.get(destination) else {
            return HashSet::new();
        };
        let private = |model: &ModelId| {
            settings
                .get(&format!("{}.json", model.provider))
                .and_then(|bytes| {
                    resolve_provider_profile(&model.provider, bytes, |parent| {
                        settings
                            .get(&format!("{parent}.json"))
                            .map(|bytes| Cow::Borrowed(bytes.as_slice()))
                            .ok_or(ProfileInheritanceError::MissingParent)
                    })
                    .ok()
                })
                .is_some_and(|bytes| serde_json::from_slice::<PrivateProfile>(&bytes).is_ok())
        };
        if !private(destination) {
            return HashSet::new();
        }
        self.provider_runtime
            .model_routes
            .iter()
            .filter(|(source, owner)| {
                *owner == connection
                    && source.model == destination.model
                    && source.provider != destination.provider
                    && self.unique_provider_model_publisher(source) == Some(connection)
                    && private(source)
                    && self
                        .provider_runtime
                        .model_info
                        .get(*source)
                        .is_some_and(|info| {
                            info.supports_parallel_tool_calls == target.supports_parallel_tool_calls
                        })
            })
            .map(|(source, _)| source.clone())
            .collect()
    }

    /// Require one publishing connection, not merely the routing map's winner
    /// when multiple configured providers declare the same exact model ID.
    fn unique_provider_model_publisher(&self, model: &ModelId) -> Option<&ConnectionId> {
        let mut publishers =
            self.provider_runtime
                .models_by_extension
                .iter()
                .filter_map(|(connection, models)| {
                    models
                        .iter()
                        .any(|info| &info.id == model)
                        .then_some(connection)
                });
        let publisher = publishers.next()?;
        publishers.next().is_none().then_some(publisher)
    }
}

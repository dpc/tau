//! Periodic quota reads share the Secret deadline actor, never the prompt FIFO.
//! OAuth rotation belongs to inference; idle telemetry only uses a live bearer.

use super::*;

#[cfg(test)]
mod tests;

/// Owned by one quota profile until reply, timeout or supersession.
pub(super) struct Pending {
    /// Secret read issue order for model publication.
    observation_seq: u64,
    /// Caller-owned asynchronous Secret RPC.
    request_id: String,
    /// Input can overtake the timer message, but never this deadline.
    deadline: Instant,
    /// Selected settings that supplied the requested credential reference.
    profiles: BuiltinProviderProfiles,
}

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    /// A prompt, synchronous reload or broadcast cancellation can overtake
    /// our read. Retire it before newer credentials or cancel-all take effect.
    pub(super) fn supersede_quota_reads(&mut self, selected: Option<&ProviderName>) {
        let pending = self
            .quota
            .profiles
            .iter_mut()
            .filter_map(|(provider, profile)| {
                if selected.is_some_and(|name| name != provider) {
                    return None;
                }
                let read = profile.credential_read.take()?;
                Some((provider.clone(), profile.epoch.clone(), read.request_id))
            })
            .collect::<Vec<_>>();
        for (provider, epoch, id) in pending {
            if let Some(deadlines) = &self.credential_admission.deadlines {
                deadlines.cancel(id);
            }
            self.schedule_quota_refresh(provider, epoch, QUOTA_FETCH_MIN_INTERVAL);
        }
    }

    /// A new epoch or timer replaces the pending correlation in place.
    pub(super) fn take_quota_read(&mut self, id: &str) -> Option<(ProviderName, Pending)> {
        self.quota
            .profiles
            .iter_mut()
            .find_map(|(provider, profile)| {
                if profile.credential_read.as_ref()?.request_id != id {
                    return None;
                }
                Some((provider.clone(), profile.credential_read.take()?))
            })
    }

    /// Losing credential access transiently says nothing about the account
    /// or the outcome of any independent usage fetch.
    pub(super) fn retry_quota_read(&mut self, provider: ProviderName) {
        let Some(profile) = self.quota.profiles.get_mut(&provider) else {
            return;
        };
        let delay = QUOTA_FETCH_MIN_INTERVAL
            .saturating_mul(1_u32 << profile.credential_failures.min(4))
            .min(QUOTA_REFRESH_INTERVAL);
        profile.credential_failures = profile.credential_failures.saturating_add(1);
        let epoch = profile.epoch.clone();
        self.schedule_quota_refresh(provider, epoch, delay);
    }

    /// Start at most one read per profile. A real fetch already owns its
    /// successor timer; a concurrent admission gets first use of the Secret.
    pub(super) fn refresh_quota_if_current(
        &mut self,
        provider: ProviderName,
        epoch: tau_proto::ProviderQuotaEpoch,
        generation: u64,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if self.input_closed || !self.quota.refresh_is_current(&provider, &epoch, generation) {
            return Ok(());
        }
        let profile = &self.quota.profiles[&provider];
        if profile.fetch_in_flight || profile.credential_read.is_some() {
            return Ok(());
        }
        if self
            .credential_admission
            .admissions
            .iter()
            .any(|a| a.kind.model().provider == provider)
        {
            self.schedule_quota_refresh(provider, epoch, QUOTA_FETCH_MIN_INTERVAL);
            return Ok(());
        }
        let profiles = load_fresh_provider_profiles(
            &mut self.load_prompt_profiles,
            &self.configuration.codemode,
            &provider,
        );
        let Some(reference) = profiles.chatgpt_credential_reference(&provider) else {
            return self.retire_quota_profile(&provider, handle);
        };
        let Some(client) = &self.extension_data_client else {
            self.retry_quota_read(provider);
            return Ok(());
        };
        let observation_seq = self.declared.issue_read();
        let Ok(request_id) = client.start_request(
            tau_proto::ExtensionDataScope::Secret,
            tau_proto::ExtensionDataRequestOp::ReadFile {
                path: reference.path().clone(),
            },
        ) else {
            self.retry_quota_read(provider);
            return Ok(());
        };
        let deadline = self.arm_prompt_credential_timeout(request_id.clone());
        let profile = self
            .quota
            .profiles
            .get_mut(&provider)
            .expect("current profile");
        profile.credential_read = Some(Pending {
            observation_seq,
            request_id,
            deadline,
            profiles,
        });
        Ok(())
    }

    /// Only definitive credential observations can change published state.
    pub(super) fn route_credential_result(
        &mut self,
        result: tau_proto::ExtensionDataResult,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if let Some(call) = self.images.tools.take_credentials(&result.request_id) {
            return self.finish_image_credentials(call, result, handle);
        }
        let Some((provider, mut read)) = self.take_quota_read(&result.request_id) else {
            return self.handle_extension_data_result(result);
        };
        if let Some(deadlines) = &self.credential_admission.deadlines {
            deadlines.cancel(result.request_id.clone());
        }
        if self.input_closed {
            return Ok(());
        }
        if read.deadline <= Instant::now() {
            self.retry_quota_read(provider);
            return Ok(());
        }
        if matches!(
            result.result,
            tau_proto::ExtensionDataResultPayload::Error {
                kind: tau_proto::ExtensionDataErrorKind::Io,
                ..
            }
        ) {
            tracing::warn!(target: LOG_TARGET, provider = %provider, "quota credential read failed: I/O error; retrying with backoff");
            self.retry_quota_read(provider);
            return Ok(());
        }
        let observations = crate::hydrate_selected_reply(&mut read.profiles, result.result);
        self.configuration.exports.observe_async(
            &provider,
            &result.request_id,
            &read.profiles,
            &observations,
        );
        self.publish_selected_models_if_changed(
            read.observation_seq,
            &provider,
            &read.profiles,
            observations,
            handle,
        )?;
        self.resume_quota_refresh(provider, read.profiles, handle)
    }

    /// Compare identity even for expired replacements. Expiry alone can
    /// wait for prompt-owned rotation; a different account cannot inherit fill.
    fn resume_quota_refresh(
        &mut self,
        provider: ProviderName,
        profiles: BuiltinProviderProfiles,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some(BuiltinProviderProfile::Chatgpt(profile)) = profiles.providers.get(&provider)
        else {
            return self.retire_quota_profile(&provider, handle);
        };
        let Some(model) = profile.catalog(&provider).into_iter().next() else {
            return self.retire_quota_profile(&provider, handle);
        };
        let backend = chatgpt_prompt_backend(&model.id, profile);
        let PromptBackend::Responses(config) = &backend else {
            unreachable!()
        };
        if profile.auth.access_token.trim().is_empty()
            || backend_profile_identity(&backend).is_some_and(|identity| {
                self.oauth_refresh_rejections
                    .is_unauthorized(&provider, identity)
            })
        {
            return self.retire_quota_profile(&provider, handle);
        }
        if oauth_token_is_expired(profile.auth.expires_at_ms) {
            if profile.auth.refresh_token.trim().is_empty()
                || self.quota.profiles[&provider].identity != quota_profile_identity(config)
                || self
                    .oauth_refresh_rejections
                    .rejection(&provider, &profile.auth)
                    .is_some()
            {
                return self.retire_quota_profile(&provider, handle);
            }
            self.retry_quota_read(provider);
            return Ok(());
        }
        self.quota
            .profiles
            .get_mut(&provider)
            .expect("current profile")
            .credential_failures = 0;
        if !self.ensure_quota_profile(&provider, config, handle)?
            && let Some(epoch) = self.quota.profile_epoch(&provider)
        {
            self.schedule_quota_refresh(provider, epoch, QUOTA_FETCH_MIN_INTERVAL);
        }
        Ok(())
    }

    fn retire_quota_profile(
        &mut self,
        provider: &ProviderName,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        self.clear_prewarm_profile(provider);
        if let Some(event) = self.quota.clear_profile(provider) {
            handle.send(quota_report_message(event))?;
        }
        Ok(())
    }
}

//! Receipt-relative admission and terminal ownership for optional cache
//! refreshes.

use std::thread;
use std::time::{Duration, Instant};

use tau_client::{ClientHandle, ClientResult};
use tau_proto::{ModelId, ProviderName};

use crate::{
    BuiltinProviderProfiles, PendingPromptAdmission, PendingPromptAdmissionKind, PrewarmExecution,
    PrewarmKey, PromptBackend, ProviderGeneration, ProviderRuntime, WorkerMessage,
    debug_provider_requests_for, resolve_prompt_backend_without_refresh,
    send_cache_refresh_terminal, send_worker_message,
};

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    /// Captures receipt authority before starting any asynchronous credentials.
    pub(super) fn cache_refresh_backend(
        &mut self,
        refresh: tau_proto::AgentCacheRefreshRequested,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let deadline =
            Instant::now() + Duration::from_millis(u64::from(refresh.stop_after_millis.get()));
        let Some(model) = refresh.prompt.model.clone() else {
            return send_cache_refresh_terminal(
                handle,
                refresh.refresh_id,
                tau_proto::ProviderCacheRefreshStatus::Unsupported,
            );
        };
        self.start_provider_credential_read(PendingPromptAdmissionKind::CacheRefresh {
            refresh,
            model,
            deadline,
        })
    }

    /// Transfers a ready maintenance admission to its sole worker terminal
    /// owner.
    pub(super) fn start_admitted_prewarm(
        &mut self,
        request: tau_proto::AgentPromptPrewarmRequested,
        model: ModelId,
        refresh: Option<(tau_proto::ProviderCacheRefreshId, Instant)>,
        profiles: &mut BuiltinProviderProfiles,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if let Some((refresh_id, deadline)) = &refresh
            && *deadline <= Instant::now()
        {
            return send_cache_refresh_terminal(
                handle,
                refresh_id.clone(),
                tau_proto::ProviderCacheRefreshStatus::DeadlineExceeded,
            );
        }
        let Some(PromptBackend::Responses(config) | PromptBackend::ForwardedChatgpt(config)) =
            resolve_prompt_backend_without_refresh(
                &model,
                profiles,
                &mut self.oauth_refresh_rejections,
            )
        else {
            let Some((refresh_id, _)) = refresh else {
                self.clear_prewarm_profile(&model.provider);
                return Ok(());
            };
            return send_cache_refresh_terminal(
                handle,
                refresh_id,
                tau_proto::ProviderCacheRefreshStatus::Unsupported,
            );
        };
        self.reconcile_provider_profile(
            &model.provider,
            Some(ProviderGeneration::Chatgpt(config.profile_identity())),
        );
        self.reconcile_prewarm_profile(&model.provider, &config);
        let key = PrewarmKey {
            provider: model.provider,
            agent_id: request.agent_id.clone(),
            refresh_id: refresh.as_ref().map(|(id, _)| id.clone()),
        };
        let Some((generation, abort)) = self.prewarm_supervisor.begin(key.clone()) else {
            let Some((refresh_id, _)) = refresh else {
                return Ok(());
            };
            return send_cache_refresh_terminal(
                handle,
                refresh_id,
                tau_proto::ProviderCacheRefreshStatus::Failed,
            );
        };
        if let Some((_, deadline)) = &refresh {
            let deadline = *deadline;
            let deadline_abort = abort.clone();
            thread::spawn(move || {
                if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                    thread::sleep(remaining);
                }
                deadline_abort.cancel();
            });
        }
        let debug_provider_requests = debug_provider_requests_for(
            &request.session_id,
            &self.diagnostics.session_debug_allowed,
        );
        let executor = self.prewarm_executor.clone();
        let runtime = self.codex_runtime.clone();
        let image_resolution = self.image_resolution_client();
        let tx = self.worker_tx.clone();
        let waker = self
            .worker_waker
            .as_ref()
            .expect("provider runtime worker waker is installed before dispatch")
            .clone();
        thread::spawn(move || {
            let execution = PrewarmExecution {
                runtime,
                image_resolution: Some(image_resolution),
                config,
                request,
                refresh_id: refresh.as_ref().map(|(id, _)| id.clone()),
                debug_provider_requests,
                abort,
            };
            let terminal = if let Some((id, deadline)) = refresh {
                Some((
                    id,
                    execution.execute_refresh(&executor, deadline, Instant::now),
                ))
            } else {
                let _ = executor(execution);
                None
            };
            let _ = send_worker_message(
                &tx,
                &waker,
                WorkerMessage::PrewarmDone {
                    key,
                    generation,
                    terminal,
                },
            );
        });
        Ok(())
    }

    /// Cancels local timers without revoking another OAuth consumer's
    /// authority.
    pub(super) fn cancel_admission_deadlines(&self, admission: &PendingPromptAdmission) {
        if let Some(deadlines) = &self.credential_admission.deadlines {
            if let Some(id) = &admission.request_id {
                deadlines.cancel(id.clone());
            }
            if let PendingPromptAdmissionKind::CacheRefresh { refresh, .. } = &admission.kind {
                deadlines.cancel(format!("cache-refresh:{}", refresh.refresh_id));
            }
        }
    }

    /// Retires pending maintenance before a later prompt or stale credential
    /// reply.
    pub(super) fn cancel_pending_cache_refresh(
        &mut self,
        id: &tau_proto::ProviderCacheRefreshId,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let index = self
            .credential_admission
            .admissions
            .iter()
            .position(|admission| {
                matches!(&admission.kind, PendingPromptAdmissionKind::CacheRefresh { refresh, .. }
                if &refresh.refresh_id == id)
            });
        if let Some(index) = index {
            let admission = self
                .credential_admission
                .admissions
                .remove(index)
                .expect("located admission");
            self.cancel_admission_deadlines(&admission);
            if let Some(key) = &admission.oauth_refresh {
                self.prune_unreferenced_prompt_oauth(key);
            }
            self.finish_canceled_admission(&admission, handle)?;
        }
        Ok(())
    }

    /// Reports pending maintenance cancellation while shutdown can still write.
    pub(super) fn cancel_pending_cache_refreshes(
        &mut self,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        while let Some(id) = self
            .credential_admission
            .admissions
            .iter()
            .find_map(|admission| match &admission.kind {
                PendingPromptAdmissionKind::CacheRefresh { refresh, .. } => {
                    Some(refresh.refresh_id.clone())
                }
                _ => None,
            })
        {
            self.cancel_pending_cache_refresh(&id, handle)?;
        }
        Ok(())
    }

    /// Enforces the receipt deadline even while Secret or OAuth work is held.
    pub(super) fn expire_pending_cache_refreshes(
        &mut self,
        now: Instant,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        while let Some(index) = self
            .credential_admission
            .admissions
            .iter()
            .position(|admission| {
                matches!(&admission.kind, PendingPromptAdmissionKind::CacheRefresh { deadline, .. }
                if *deadline <= now)
            })
        {
            let admission = self
                .credential_admission
                .admissions
                .remove(index)
                .expect("expired admission");
            self.cancel_admission_deadlines(&admission);
            if let Some(key) = &admission.oauth_refresh {
                self.prune_unreferenced_prompt_oauth(key);
            }
            if let PendingPromptAdmissionKind::CacheRefresh { refresh, .. } = admission.kind {
                send_cache_refresh_terminal(
                    handle,
                    refresh.refresh_id,
                    tau_proto::ProviderCacheRefreshStatus::DeadlineExceeded,
                )?;
            }
        }
        Ok(())
    }
}

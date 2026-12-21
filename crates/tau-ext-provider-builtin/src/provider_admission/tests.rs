//! Admission races between worker settlement and credential FIFO drain.

use tau_provider_codex::oauth::OAuthError;

use super::*;
use crate::openai_tests::cache_refresh_admission_tests::{reply, with_runtime};
use crate::openai_tests::{chatgpt_auth, input_event, prompt};
use crate::tests::{stage_prompt_oauth_test_flight, test_preparation};

/// A canonical 401 can arrive after a shared flight has already settled.
/// Neither draining both messages together nor parking behind a Secret
/// read should let the rejected mode reach Prepared with a usable token.
#[test]
fn prompt_oauth_401_overtakes_settled_waiter_before_preparation() {
    for parked in [false, true] {
        with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let mut profiles = profiles_with_chatgpt_auth(OpenAiAuth {
                expires_at_ms: now_ms().saturating_add(60_000),
                ..chatgpt_auth()
            });
            profiles.apply_codemode(
                &serde_json::from_value(serde_json::json!([
                    {"model":"*/gpt-6.*","mode":"exclusive"}
                ]))
                .expect("rules"),
            );

            // Capture a real running job so its failure follows normal
            // cancellation, identity and episode reconciliation.
            let (tx, rx) = mpsc::channel();
            state.prompt_executor = Arc::new(move |execution| {
                tx.send(execution.job).expect("capture running job");
            });
            state.prompt_concurrency_limit = 1;
            let mut running = prompt();
            running.model.model = ModelName::new("gpt-5.3-codex");
            state
                .finish_provider_preparation(
                    test_preparation(&running, "running"),
                    &mut profiles,
                    true,
                    None,
                    &handle,
                )
                .expect("prepare");
            state.grant_provider_attempts(&handle).expect("grant");
            state
                .execute_provider_attempt(
                    tau_proto::ProviderAttemptExecute {
                        admission_id: "running".to_owned(),
                        prompt: running,
                    },
                    &handle,
                )
                .expect("execute");
            let job = rx.recv_timeout(Duration::from_secs(2)).expect("job");
            state.prompt_concurrency_limit = 0;

            if parked {
                state
                    .prepare_provider_attempt(test_preparation(&prompt(), "head"))
                    .expect("hold Secret");
            }
            let generation = blake3::hash(b"shared");
            let stage = |runtime: &mut _, id: &str, model: &str| {
                stage_prompt_oauth_test_flight(runtime, id, id, model, profiles.clone(), generation)
            };
            let (key, owner) = stage(state, "lite", "gpt-6.2-sol");
            assert_eq!(
                stage(state, "standard", "gpt-5.3-codex"),
                (key.clone(), owner)
            );
            state
                .worker_tx
                .send(WorkerMessage::PromptOAuthRefreshFinished {
                    key,
                    owner,
                    result: Err(OAuthError::from_http_response(502, "{}")),
                })
                .expect("transient failure");
            if parked {
                state
                    .drain_workers_and_start_prompts(&handle)
                    .expect("park");
                assert!(state.provider_admission.queued.is_empty());
                assert!(state.credential_admission.oauth_refreshes.is_empty());
                state.release_provider_attempt("head");
            }
            state
                .worker_tx
                .send(WorkerMessage::Retry {
                    job: Box::new(job),
                    decision: RetryDecision::new(RetryClass::Auth),
                    live_detail: None,
                    canonical_unauthorized: true,
                    terminal_backend: None,
                })
                .expect("401");
            state
                .drain_workers_and_start_prompts(&handle)
                .expect("drain");
            let queued = &state.provider_admission.queued;
            assert_eq!(queued.len(), 2);
            assert!(matches!(queued[0].backend, PromptBackend::Responses(_)));
            assert!(matches!(
                queued[1].backend,
                PromptBackend::Unavailable { .. }
            ));
            let (next, _) = stage(state, "later", "gpt-5.3-codex");
            assert!(state.credential_admission.oauth_refreshes[&next].forced);
        });
    }
}

fn cancel(id: &tau_proto::AgentPromptId) -> tau_proto::UiCancelPrompt {
    tau_proto::UiCancelPrompt {
        session_id: prompt().session_id,
        target_agent_id: Some(prompt().agent_id),
        agent_prompt_id: Some(id.clone()),
    }
}

/// Model a third attempt so neither retry APID doubles as the episode key.
fn successor(state: &mut ProviderAdmissionState) -> tau_proto::ProviderAttemptPreparation {
    for (episode, failed) in [("episode", "failed"), ("other", "peer")] {
        state.pins.insert(
            episode.parse().expect("episode"),
            provider_episode_pins::ProviderEpisodePins {
                failed_attempt: failed.parse().expect("failed"),
                chatgpt: None,
                grok: None,
            },
        );
    }
    tau_proto::ProviderAttemptPreparation {
        episode_id: "episode".parse().expect("episode"),
        attempt: tau_proto::ProviderAttempt::new(3).expect("attempt"),
        mode: tau_proto::ProviderAttemptPreparationMode::Automatic {
            previous_agent_prompt_id: "failed".parse().expect("failed"),
        },
        ..test_preparation(&prompt(), "successor")
    }
}

#[test]
fn retry_cancel_targets_failed_attempt_after_optional_successor_release() {
    for preparing in [false, true] {
        with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let request = successor(&mut state.provider_admission);
            let episode = request.episode_id.clone();
            let failed = state.provider_admission.pins[&episode]
                .failed_attempt
                .clone();
            if preparing {
                state.prepare_provider_attempt(request).expect("prepare");
                assert_eq!(state.credential_admission.admissions.len(), 1);
                state.release_provider_attempt("successor");
                assert!(state.credential_admission.admissions.is_empty());
                assert!(state.provider_admission.pins.contains_key(&episode));
            }
            state
                .handle_cancel_prompt(cancel(&failed), &handle)
                .expect("cancel");
            assert!(!state.provider_admission.pins.contains_key(&episode));
            assert_eq!(state.provider_admission.pins.len(), 1);
            assert!(!state.cancellation.is_canceled(&failed));
        });
    }
}

#[test]
fn cancel_before_or_during_secret_read_retires_retry_without_grant_or_terminal() {
    for before in [false, true] {
        let frames = with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let request = successor(&mut state.provider_admission);
            let episode = request.episode_id.clone();
            let id = request.agent_prompt_id.clone();
            if before {
                state
                    .handle_cancel_prompt(cancel(&id), &handle)
                    .expect("cancel");
                assert!(state.cancellation.is_canceled(&id));
            }
            state.prepare_provider_attempt(request).expect("prepare");
            let rpc = state.credential_admission.admissions[0]
                .request_id
                .clone()
                .expect("Secret");
            if !before {
                state
                    .handle_cancel_prompt(cancel(&id), &handle)
                    .expect("cancel");
                assert!(state.credential_admission.admissions.is_empty());
            }
            state
                .handle_extension_data_result(reply(rpc, false))
                .expect("reply");
            state
                .drain_workers_and_start_prompts(&handle)
                .expect("drain");
            assert!(state.credential_admission.admissions.is_empty());
            assert!(!state.provider_admission.pins.contains_key(&episode));
            assert_eq!(state.provider_admission.pins.len(), 1);
            assert!(!state.cancellation.is_canceled(&id));
        });
        assert!(!frames.iter().filter_map(input_event).any(|event| matches!(
            event,
            Event::ProviderAttemptAdmissionReported(_)
                | Event::ProviderResponseFinishedReported(_)
                | Event::ProviderAttemptFailedReported(_)
        )));
    }
}

#[test]
fn cancel_queued_or_ready_successor_invalidates_execute_and_admits_peer() {
    for ready in [false, true] {
        with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
            let request = successor(&mut state.provider_admission);
            let episode = request.episode_id.clone();
            let id = request.agent_prompt_id.clone();
            let mut peer = prompt();
            peer.agent_prompt_id = "next".parse().expect("peer");
            for preparation in [request, test_preparation(&peer, "next")] {
                state
                    .finish_provider_preparation(preparation, &mut profiles, true, None, &handle)
                    .expect("prepare");
            }
            state.prompt_concurrency_limit = usize::from(ready);
            state.grant_provider_attempts(&handle).expect("grant");
            assert_eq!(
                state.provider_admission.ready.contains_key("successor"),
                ready
            );
            state
                .handle_cancel_prompt(cancel(&id), &handle)
                .expect("cancel");
            state.prompt_concurrency_limit = 1;
            state.grant_provider_attempts(&handle).expect("grant");
            assert!(state.provider_admission.ready.contains_key("next"));
            state
                .execute_provider_attempt(
                    tau_proto::ProviderAttemptExecute {
                        admission_id: "successor".to_owned(),
                        prompt: prompt(),
                    },
                    &handle,
                )
                .expect("execute");
            assert_eq!(state.active_prompts, 0);
            assert!(!state.provider_admission.pins.contains_key(&episode));
            assert!(!state.cancellation.is_canceled(&id));
        });
    }
}

#[test]
fn executing_cancel_wakes_worker_and_wins_at_commit() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
        let prompt = prompt();
        let id = prompt.agent_prompt_id.clone();
        let (tx, rx) = mpsc::channel();
        state.prompt_executor = Arc::new(move |execution| tx.send(execution.job).expect("capture"));
        state.prompt_concurrency_limit = 1;
        state
            .finish_provider_preparation(
                test_preparation(&prompt, "running"),
                &mut profiles,
                true,
                None,
                &handle,
            )
            .expect("prepare");
        state.grant_provider_attempts(&handle).expect("grant");
        state
            .execute_provider_attempt(
                tau_proto::ProviderAttemptExecute {
                    admission_id: "running".to_owned(),
                    prompt,
                },
                &handle,
            )
            .expect("execute");
        let job = rx.recv_timeout(Duration::from_secs(2)).expect("job");
        let (wake, woke) = mpsc::channel();
        let _guard = state.cancellation.register_abort_waker(
            &id,
            job.cancel_generation,
            Arc::new(move || wake.send(()).expect("wake")),
        );
        let terminal = simple_finished(
            id.clone(),
            job.prompt.agent_id,
            job.prompt.originator,
            "worker result",
        );
        state
            .handle_cancel_prompt(cancel(&id), &handle)
            .expect("cancel");
        woke.try_recv().expect("targeted wake");
        state
            .commit_worker_output(
                prepare_worker_report(HarnessInputMessage::emit_transient(
                    Event::ProviderResponseFinishedReported(terminal),
                ))
                .expect("output"),
                job.cancel_generation,
                &id,
                &handle,
            )
            .expect("commit");
        assert!(!state.cancellation.is_canceled(&id));
        assert!(!state.provider_admission.executing.contains_key(&id));
    });
    let errors: Vec<_> = frames
        .iter()
        .filter_map(input_event)
        .filter_map(|event| match event {
            Event::ProviderResponseFinishedReported(report) => Some(report.error.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(errors, [Some("(cancelled by harness)")]);
}

/// An inconclusive Secret read must fail only its admission. Removing the model
/// would keep the harness from ever requesting a fresh preparation.
#[test]
fn credential_timeout_preserves_model_and_quota_until_confirmed_loss() {
    check_read_recovery("timeout", "provider credential read timed out");
}

#[test]
fn credential_io_preserves_model_and_quota_until_confirmed_loss() {
    check_read_recovery("io", "provider credential read failed: I/O error");
}

fn check_read_recovery(failure: &str, diagnostic: &str) {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        state.prompt_concurrency_limit = 0;
        let provider = prompt().model.provider;
        let epoch = state.quota.profile_epoch(&provider).expect("quota");
        let valid = reply(String::new(), false).result;
        for id in ["initial", failure, "recovered", "missing"] {
            let mut request = test_preparation(&prompt(), id);
            if id == "recovered" {
                request.mode = tau_proto::ProviderAttemptPreparationMode::Automatic {
                    previous_agent_prompt_id: request.agent_prompt_id.clone(),
                };
                request.attempt = tau_proto::ProviderAttempt::new(2).expect("attempt");
                request.agent_prompt_id = "retry".parse().expect("id");
            }
            state.prepare_provider_attempt(request).expect("prepare");
            let request_id = state.credential_admission.admissions[0]
                .request_id
                .clone()
                .expect("read");
            let mut response = tau_proto::ExtensionDataResult {
                request_id: request_id.clone(),
                result: valid.clone(),
            };
            if id == "timeout" {
                state
                    .worker_tx
                    .send(WorkerMessage::PromptCredentialRpcTimedOut { request_id })
                    .expect("timeout");
                state.drain_worker_messages(&handle).expect("expire");
                // Deliver the late success before the failed admission leaves
                // the FIFO.
            } else if id == "io" {
                response.result = tau_proto::ExtensionDataResultPayload::Error {
                    kind: tau_proto::ExtensionDataErrorKind::Io,
                    message: "sensitive filesystem diagnostic".into(),
                };
            } else if id == "missing" {
                response.result = tau_proto::ExtensionDataResultPayload::Error {
                    kind: tau_proto::ExtensionDataErrorKind::NotFound,
                    message: "absent".into(),
                };
            }
            state.handle_extension_data_result(response).expect("reply");
            state
                .drain_workers_and_start_prompts(&handle)
                .expect("finish");
            let prepared = state.provider_admission.queued.back().expect("prepared");
            assert_eq!(prepared.request.admission_id, id);
            assert!(prepared.refusal.is_none());
            assert_eq!(
                matches!(prepared.backend, PromptBackend::Responses(_)),
                matches!(id, "initial" | "recovered")
            );
            assert_eq!(
                state.quota.epoch_matches(&provider, &epoch),
                id != "missing"
            );
            assert_eq!(
                state
                    .declared
                    .models
                    .as_ref()
                    .expect("declaration")
                    .iter()
                    .any(|m| m.id == prompt().model),
                id != "missing"
            );
            if id == failure {
                state.prompt_concurrency_limit = 1;
                state.grant_provider_attempts(&handle).expect("grant");
                state
                    .execute_provider_attempt(
                        tau_proto::ProviderAttemptExecute {
                            admission_id: id.into(),
                            prompt: prompt(),
                        },
                        &handle,
                    )
                    .expect("execute");
                state.prompt_concurrency_limit = 0;
            } else {
                state.release_provider_attempt(id);
            }
        }
    });
    let failures: Vec<_> = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderAttemptFailedReported(report)) => {
                assert_eq!(report.error.as_deref(), Some(diagnostic));
                Some(report.category)
            }
            _ => None,
        })
        .collect();
    assert_eq!(failures, [tau_proto::ProviderRetryCategory::Transport]);
    let epochs: Vec<_> = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderAttemptAdmissionReported(report)) => Some(report.profile_epoch),
            _ => None,
        })
        .collect();
    assert_eq!(epochs, [1, 1, 1, 1, 2]);
}

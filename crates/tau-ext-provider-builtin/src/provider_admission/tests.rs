//! Admission races between worker settlement and credential FIFO drain.

use super::*;
use crate::openai_tests::cache_refresh_admission_tests::with_runtime;
use crate::openai_tests::{chatgpt_auth, prompt};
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
                    result: Err(tau_provider_codex::oauth::OAuthError::from_http_response(
                        502, "{}",
                    )),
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

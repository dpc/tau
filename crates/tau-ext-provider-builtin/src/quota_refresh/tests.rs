use super::*;
use crate::openai_tests::cache_refresh_admission_tests::{reply, with_runtime};
use crate::openai_tests::{chatgpt_auth, input_event, prompt};
use crate::tests::test_preparation;

type State = ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>;

/// Complete the fixture's reserved fetch and deliver its next timer.
fn due(state: &mut State, handle: &ClientHandle) -> String {
    let provider = prompt().model.provider;
    let profile = state.quota.profiles.get_mut(&provider).expect("profile");
    profile.fetch_in_flight = false;
    let epoch = profile.epoch.clone();
    let generation = state
        .quota
        .schedule_refresh(&provider, &epoch)
        .expect("timer");
    state
        .worker_tx
        .send(WorkerMessage::QuotaRefreshDue {
            provider: provider.clone(),
            profile_epoch: epoch,
            refresh_generation: generation,
        })
        .expect("due");
    state
        .drain_workers_and_start_prompts(handle)
        .expect("start read");
    state.quota.profiles[&provider]
        .credential_read
        .as_ref()
        .expect("pending")
        .request_id
        .clone()
}

fn error(
    request_id: String,
    kind: tau_proto::ExtensionDataErrorKind,
) -> tau_proto::ExtensionDataResult {
    tau_proto::ExtensionDataResult {
        request_id,
        result: tau_proto::ExtensionDataResultPayload::Error {
            kind,
            message: String::new(),
        },
    }
}

#[test]
fn quota_withheld_secret_cannot_delay_preparation_or_undo_it() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        let held = due(state, &handle);
        state
            .prepare_provider_attempt(test_preparation(&prompt(), "prompt"))
            .expect("prepare");
        let id = state
            .credential_admission
            .admissions
            .front()
            .expect("prompt")
            .request_id
            .clone()
            .expect("read");
        state
            .route_credential_result(reply(id, false), &handle)
            .expect("prompt read");
        state
            .drain_workers_and_start_prompts(&handle)
            .expect("grant");
        state
            .route_credential_result(
                error(held, tau_proto::ExtensionDataErrorKind::NotFound),
                &handle,
            )
            .expect("late");
    });
    assert!(frames.iter().any(
        |frame| matches!(input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
        if report.stage == tau_proto::ProviderAttemptAdmissionStage::Prepared)
    ));
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame),
        Some(Event::ProviderQuotaClearReported(_))
    )));
}

#[test]
fn quota_transient_failure_and_timeout_rearm_without_publication() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        let provider = prompt().model.provider;
        let epoch = state.quota.profile_epoch(&provider).expect("epoch");
        for timeout in [false, true] {
            let id = due(state, &handle);
            let generation = state.quota.profiles[&provider].refresh_generation;
            if timeout {
                state
                    .worker_tx
                    .send(WorkerMessage::PromptCredentialRpcTimedOut {
                        request_id: id.clone(),
                    })
                    .expect("deadline");
                state
                    .drain_workers_and_start_prompts(&handle)
                    .expect("timeout");
            } else {
                state
                    .route_credential_result(
                        error(id.clone(), tau_proto::ExtensionDataErrorKind::Io),
                        &handle,
                    )
                    .expect("io");
            }
            state
                .route_credential_result(
                    error(id, tau_proto::ExtensionDataErrorKind::NotFound),
                    &handle,
                )
                .expect("late");
            assert!(state.quota.epoch_matches(&provider, &epoch));
            assert!(state.quota.profiles[&provider].refresh_generation > generation);
        }
        // Input dispatch beats the deadline actor's wakeup.
        let id = due(state, &handle);
        let profile = state.quota.profiles.get_mut(&provider).expect("profile");
        profile.credential_read.as_mut().expect("pending").deadline = Instant::now();
        let prior = profile.refresh_generation;
        state
            .route_credential_result(
                error(id, tau_proto::ExtensionDataErrorKind::NotFound),
                &handle,
            )
            .expect("expired reply");
        assert!(state.quota.epoch_matches(&provider, &epoch));
        let generation = state.quota.profiles[&provider].refresh_generation;
        assert!(generation > prior);
        state
            .quota
            .profiles
            .get_mut(&provider)
            .expect("profile")
            .fetch_in_flight = true;
        state
            .refresh_quota_if_current(provider.clone(), epoch, generation, &handle)
            .expect("coalesce");
        let current = &state.quota.profiles[&provider];
        assert!(current.fetch_in_flight && current.credential_read.is_none());
    });
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame),
        Some(Event::ProviderQuotaClearReported(_))
    )));
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(input_event(frame), Some(Event::ProviderModelsDeclared(_))))
            .count(),
        1,
        "startup only"
    );
}

#[test]
fn quota_expiry_waits_for_same_identity_but_retires_replacement_or_missing_credentials() {
    for (missing, blank_refresh) in [(false, false), (true, false), (false, true)] {
        with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let provider = prompt().model.provider;
            let epoch = state.quota.profile_epoch(&provider).expect("epoch");
            for changed in [false, true] {
                let id = due(state, &handle);
                let result = if changed && missing {
                    error(id, tau_proto::ExtensionDataErrorKind::NotFound)
                } else {
                    let mut auth = chatgpt_auth();
                    auth.expires_at_ms = 1;
                    if changed && blank_refresh {
                        auth.refresh_token.clear();
                    } else if changed {
                        auth.account_id = Some("other".into());
                    }
                    tau_proto::ExtensionDataResult {
                        request_id: id,
                        result: tau_proto::ExtensionDataResultPayload::Ok {
                            value: tau_proto::ExtensionDataValue::ReadFile {
                                contents: tau_provider::credential_codec::encode(
                                    &credential_record::ChatGptOAuthCredential::from(auth),
                                )
                                .expect("credential"),
                            },
                        },
                    }
                };
                state
                    .route_credential_result(result, &handle)
                    .expect("quota read");
                assert_eq!(state.quota.epoch_matches(&provider, &epoch), !changed);
            }
        });
    }
}

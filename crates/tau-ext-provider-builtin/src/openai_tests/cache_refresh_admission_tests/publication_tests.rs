//! Credential issue order is independent of prompt FIFO and maintenance
//! completion.
use tau_proto::{
    ExtensionDataErrorKind, ExtensionDataResult, ExtensionDataResultPayload as Payload,
};

use super::*;
use crate::tests::grok::login_profiles;

fn missing() -> Payload {
    Payload::Error {
        kind: ExtensionDataErrorKind::NotFound,
        message: String::new(),
    }
}

fn begin(runtime: &mut TestRuntime, id: &str) -> String {
    let mut job = prompt();
    job.agent_prompt_id = id.parse().expect("id");
    runtime
        .state_mut()
        .prepare_provider_attempt(crate::tests::test_preparation(&job, id))
        .expect("prepare");
    runtime
        .state()
        .credential_admission
        .admissions
        .back()
        .expect("pending")
        .request_id
        .clone()
        .expect("read")
}

fn drain(runtime: &mut TestRuntime) {
    let handle = runtime.handle();
    runtime
        .state_mut()
        .drain_prompt_admissions(&handle)
        .expect("drain");
}

/// Model the synchronous hydration boundary while earlier replies remain
/// deferred.
fn sync_read(runtime: &mut TestRuntime, payload: Payload, full: bool) {
    let handle = runtime.handle();
    let state = runtime.state_mut();
    let provider = prompt().model.provider;
    let mut selected = profiles(Some(&provider));
    let observations = hydrate_selected_reply(&mut selected, payload);
    let seq = state.declared.issue_read();
    if full {
        state.publish_models_if_changed(seq, &selected, observations, &handle)
    } else {
        state
            .publish_selected_models_if_changed(seq, &provider, &selected, observations, &handle)
            .map(|_| ())
    }
    .expect("sync");
}

fn declarations(frames: &[HarnessInputMessage]) -> usize {
    frames
        .iter()
        .filter(|f| matches!(input_event(f), Some(Event::ProviderModelsDeclared(_))))
        .skip(1) // empty fixture declaration at Configure
        .count()
}

#[test]
fn deferred_prompt_cannot_reverse_sync_withdrawal_rotation_or_login() {
    for full in [false, true] {
        for (old, current) in [
            (reply(String::new(), false).result, missing()),
            (missing(), reply(String::new(), false).result),
            (
                reply(String::new(), false).result,
                reply(String::new(), true).result,
            ),
        ] {
            let frames = with_runtime(|runtime| {
                sync_read(runtime, current.clone(), full);
                let request_id = begin(runtime, "prompt-preparation");
                // No-op re-observation still supersedes the deferred read.
                sync_read(runtime, current.clone(), full);
                if current != missing() {
                    let identity = InferenceProfileIdentity::from_test_value(33);
                    runtime
                        .state_mut()
                        .compact_profile_identities
                        .insert(prompt().model, identity);
                    runtime
                        .state_mut()
                        .unavailable_compact_identities
                        .insert(identity);
                }
                let compact = runtime.state().compact_profile_identities.clone();
                let unavailable = runtime.state().unavailable_compact_identities.clone();
                let prior = runtime.state().declared.credential_observations.clone();
                runtime
                    .state_mut()
                    .handle_extension_data_result(ExtensionDataResult {
                        request_id,
                        result: old,
                    })
                    .expect("deferred");
                drain(runtime);
                let state = runtime.state();
                assert_eq!(state.declared.credential_observations, prior);
                assert_eq!(
                    state.declared.models.as_ref().expect("models").is_empty(),
                    current == missing()
                );
                assert_eq!(state.compact_profile_identities, compact);
                assert_eq!(state.unavailable_compact_identities, unavailable);
            });
            assert_prompt_prepared(&frames);
            assert_eq!(declarations(&frames), 1);
        }
    }
}

#[test]
fn parked_prompt_cannot_reverse_maintenance_or_sync_withdrawal() {
    for maintenance in [false, true] {
        let frames = with_runtime(|runtime| {
            begin(runtime, "head");
            prepare_with(
                runtime,
                "prompt-preparation",
                reply(String::new(), false).result,
            );
            drain(runtime);
            assert_eq!(runtime.state().credential_admission.admissions.len(), 2);
            if maintenance {
                let (request_id, _) = request(runtime);
                runtime
                    .state_mut()
                    .handle_extension_data_result(ExtensionDataResult {
                        request_id,
                        result: missing(),
                    })
                    .expect("maintenance");
                drain(runtime);
            } else {
                sync_read(runtime, missing(), false);
            }
            runtime.state_mut().release_provider_attempt("head");
            drain(runtime);
            let state = runtime.state();
            assert!(state.declared.models.as_ref().expect("models").is_empty());
            assert!(state.compact_profile_identities.is_empty());
            assert!(state.credential_admission.admissions.is_empty());
        });
        assert_prompt_prepared(&frames);
        assert_eq!(declarations(&frames), 1);
        if maintenance {
            assert_terminal(&frames, tau_proto::ProviderCacheRefreshStatus::Unsupported);
        }
    }
}

#[test]
fn oauth_waiters_publish_only_a_newer_definitive_reload() {
    for (before, failed) in [(true, false), (false, false), (true, true)] {
        let frames = with_runtime(|runtime| {
            let payload = reply(String::new(), true).result;
            prepare_with(runtime, "prompt-preparation", payload.clone());
            prepare_with(runtime, "peer", payload);
            let (key, owner) = runtime
                .state()
                .credential_admission
                .oauth_refreshes
                .iter()
                .map(|(k, v)| (k.clone(), v.owner))
                .next()
                .expect("flight");
            runtime
                .state_mut()
                .handle_prompt_oauth_refresh_finished(key, owner, Ok(rotated()))
                .expect("OAuth");
            let pending = |r: &TestRuntime| {
                r.state()
                    .credential_admission
                    .oauth_rpcs
                    .keys()
                    .next()
                    .cloned()
                    .expect("RPC")
            };
            if before {
                sync_read(runtime, missing(), false);
            }
            let request_id = pending(runtime);
            runtime
                .state_mut()
                .handle_extension_data_result(ExtensionDataResult {
                    request_id,
                    result: Payload::Ok {
                        value: tau_proto::ExtensionDataValue::CompareAndSwapFile,
                    },
                })
                .expect("CAS");
            if !before {
                sync_read(runtime, missing(), false);
            }
            let mut reload = reply(pending(runtime), false);
            if failed {
                reload.result = Payload::Error {
                    kind: ExtensionDataErrorKind::Io,
                    message: String::new(),
                };
            }
            runtime
                .state_mut()
                .handle_extension_data_result(reload)
                .expect("reload");
            drain(runtime);
            let state = runtime.state();
            assert_eq!(
                state.declared.models.as_ref().expect("models").is_empty(),
                !before || failed
            );
            assert_eq!(
                state.compact_profile_identities.is_empty(),
                !before || failed
            );
        });
        assert_prompt_prepared(&frames);
        assert_eq!(declarations(&frames), 1 + usize::from(before && !failed));
    }
}

#[test]
fn first_selected_publication_does_not_supersede_another_provider() {
    let frames = with_runtime(|runtime| {
        let request_id = begin(runtime, "prompt-preparation");
        let handle = runtime.handle();
        let state = runtime.state_mut();
        assert!(state.declared.models.is_none());
        let seq = state.declared.issue_read();
        let grok = login_profiles("fixture", "subject-a");
        state
            .publish_selected_models_if_changed(
                seq,
                &ProviderName::new("grok"),
                &grok,
                BTreeMap::new(),
                &handle,
            )
            .expect("other provider");
        state
            .handle_extension_data_result(reply(request_id, false))
            .expect("deferred");
        drain(runtime);
        let models = runtime.state().declared.models.as_ref().expect("models");
        for provider in [ProviderName::new("grok"), prompt().model.provider] {
            assert!(models.iter().any(|model| model.id.provider == provider));
        }
    });
    assert_prompt_prepared(&frames);
    assert_eq!(declarations(&frames), 2);
}

#[test]
fn newer_inconclusive_reads_leave_prompt_publication_live() {
    for mode in ["timeout", "io", "full-io"] {
        let frames = with_runtime(|runtime| {
            let held = begin(runtime, "prompt-preparation");
            let handle = runtime.handle();
            if mode == "timeout" {
                let (request_id, _) = request(runtime);
                let state = runtime.state_mut();
                state
                    .worker_tx
                    .send(WorkerMessage::PromptCredentialRpcTimedOut { request_id })
                    .expect("timeout");
                state
                    .drain_workers_and_start_prompts(&handle)
                    .expect("expire");
            } else {
                sync_read(
                    runtime,
                    Payload::Error {
                        kind: ExtensionDataErrorKind::Io,
                        message: String::new(),
                    },
                    mode == "full-io",
                );
            }
            runtime
                .state_mut()
                .handle_extension_data_result(reply(held, false))
                .expect("prompt reply");
            drain(runtime);
            assert!(
                !runtime
                    .state()
                    .declared
                    .models
                    .as_ref()
                    .expect("models")
                    .is_empty()
            );
        });
        assert_prompt_prepared(&frames);
        assert_eq!(declarations(&frames), 1 + usize::from(mode == "full-io"));
    }
}

#[test]
fn full_reload_io_preserves_confirmed_models_until_definitive_read() {
    let frames = with_runtime(|runtime| {
        sync_read(runtime, reply(String::new(), false).result, true);
        let prior = runtime.state().declared.credential_observations.clone();
        sync_read(
            runtime,
            Payload::Error {
                kind: ExtensionDataErrorKind::Io,
                message: String::new(),
            },
            true,
        );
        let declared = &runtime.state().declared;
        assert_eq!(declared.credential_observations, prior);
        assert!(
            declared
                .models
                .as_ref()
                .expect("models")
                .iter()
                .any(|model| model.id == prompt().model)
        );
        sync_read(runtime, missing(), true);
        assert!(
            runtime
                .state()
                .declared
                .models
                .as_ref()
                .expect("models")
                .is_empty()
        );
    });
    assert_eq!(declarations(&frames), 2);
}

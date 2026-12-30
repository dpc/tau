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

/// A withdrawal wins against a late Secret reply and against a still-usable
/// fallback token returned after a transient OAuth failure.
#[test]
fn superseded_cache_refresh_never_dispatches() {
    for during_oauth in [false, true] {
        let frames = with_runtime(|runtime| {
            let (id, _) = request(runtime);
            if !during_oauth {
                sync_read(runtime, missing(), false);
            }
            runtime
                .state_mut()
                .handle_extension_data_result(reply(id, true))
                .expect("Secret");
            if during_oauth {
                let (key, owner) = runtime
                    .state()
                    .credential_admission
                    .oauth_refreshes
                    .iter()
                    .map(|(key, flight)| (key.clone(), flight.owner))
                    .next()
                    .expect("OAuth flight");
                sync_read(runtime, missing(), false);
                runtime
                    .state_mut()
                    .handle_prompt_oauth_refresh_finished(
                        key,
                        owner,
                        Err(tau_provider_codex::oauth::OAuthError::from_http_response(
                            502, "{}",
                        )),
                    )
                    .expect("OAuth failure");
            }
            assert!(
                runtime
                    .state()
                    .credential_admission
                    .oauth_refreshes
                    .is_empty()
            );
            drain(runtime);
            assert!(runtime.state().prewarm_supervisor.is_empty());
            assert!(runtime.state().credential_admission.admissions.is_empty());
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
        assert_terminal(&frames, tau_proto::ProviderCacheRefreshStatus::Failed);
    }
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

fn ordinary_prewarm(runtime: &mut TestRuntime) -> String {
    runtime
        .dispatch_one(live_event(
            11,
            Event::AgentPromptPrewarmRequested(prewarm()),
        ))
        .expect("prewarm");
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

#[test]
fn preparation_cancels_deferred_prewarm_before_secret_reply() {
    let frames = with_runtime(|runtime| {
        let id = ordinary_prewarm(runtime);
        assert_eq!(ordinary_prewarm(runtime), id);
        prepare_with(
            runtime,
            "prompt-preparation",
            reply(String::new(), false).result,
        );
        runtime
            .state_mut()
            .handle_extension_data_result(reply(id, true))
            .expect("late reply");
        drain(runtime);
        let state = runtime.state();
        assert!(state.prewarm_supervisor.is_empty());
        assert!(state.credential_admission.admissions.is_empty());
        assert!(state.credential_admission.oauth_refreshes.is_empty());
    });
    assert_prompt_prepared(&frames);
    assert_eq!(secret_requests(&frames).len(), 2);
}

/// A rotation that wins CAS during discovery applies to both consumers. A
/// late negative for the old identity cannot downgrade the new declaration.
#[test]
fn prewarm_and_compact_discovery_adopt_shared_cas_winner() {
    with_runtime(|runtime| {
        let handle = runtime.handle();
        let payload = reply(String::new(), true).result;
        sync_read(runtime, payload.clone(), true);
        let identity = runtime.state().compact_profile_identities[&prompt().model];
        let (tx, rx) = mpsc::channel();
        runtime.state_mut().prewarm_executor = Arc::new(move |execution| {
            tx.send(
                execution
                    .config
                    .credentials_match("winner", Some("account")),
            )
            .expect("worker");
            tau_proto::ProviderCacheRefreshStatus::Succeeded
        });
        let first = ordinary_prewarm(runtime);
        let state = runtime.state_mut();
        state
            .reconcile_unavailable_compact_route(identity, &handle)
            .expect("discover");
        let second = state
            .credential_admission
            .admissions
            .back()
            .expect("compact")
            .request_id
            .clone()
            .expect("read");
        assert_ne!(first, second);
        for request_id in [first, second] {
            state
                .handle_extension_data_result(ExtensionDataResult {
                    request_id,
                    result: payload.clone(),
                })
                .expect("read");
        }
        assert_eq!(state.credential_admission.oauth_refreshes.len(), 1);
        let (key, flight) = state
            .credential_admission
            .oauth_refreshes
            .iter()
            .next()
            .expect("flight");
        state
            .handle_prompt_oauth_refresh_finished(key.clone(), flight.owner, Ok(rotated()))
            .expect("refresh");
        let pending = |r: &TestRuntime| {
            r.state()
                .credential_admission
                .oauth_rpcs
                .keys()
                .next()
                .cloned()
                .expect("RPC")
        };
        let request_id = pending(runtime);
        runtime
            .state_mut()
            .handle_extension_data_result(ExtensionDataResult {
                request_id,
                result: Payload::Error {
                    kind: ExtensionDataErrorKind::GenerationMismatch,
                    message: String::new(),
                },
            })
            .expect("lost CAS");
        let mut auth = chatgpt_auth();
        auth.access_token = "winner".into();
        let contents = tau_provider::credential_codec::encode(
            &credential_record::ChatGptOAuthCredential::from(auth),
        )
        .expect("winner");
        let request_id = pending(runtime);
        runtime
            .state_mut()
            .handle_extension_data_result(ExtensionDataResult {
                request_id,
                result: Payload::Ok {
                    value: tau_proto::ExtensionDataValue::ReadFile { contents },
                },
            })
            .expect("reload");
        drain(runtime);
        assert!(rx.recv_timeout(Duration::from_secs(2)).expect("prewarm"));
        let state = runtime.state();
        assert!(state.credential_admission.admissions.is_empty());
        assert!(
            !state
                .compact_profile_identities
                .values()
                .any(|id| *id == identity)
        );
        assert!(state.unavailable_compact_identities.is_empty());
        assert!(
            state
                .declared
                .models
                .as_ref()
                .expect("published")
                .iter()
                .any(|m| m.standalone_compaction_threshold.is_some())
        );
    });
}

#[test]
fn rejected_prewarm_and_compact_leave_forced_refresh_to_real_prompt() {
    with_runtime(|runtime| {
        let payload = reply(String::new(), false).result;
        sync_read(runtime, payload.clone(), true);
        let handle = runtime.handle();
        let first = ordinary_prewarm(runtime);
        let state = runtime.state_mut();
        let identity = state.compact_profile_identities[&prompt().model];
        state
            .reconcile_unavailable_compact_route(identity, &handle)
            .expect("discover");
        let second = state
            .credential_admission
            .admissions
            .back()
            .expect("compact")
            .request_id
            .clone()
            .expect("read");
        let backend = resolve_prompt_backend_without_refresh(
            &prompt().model,
            &mut profiles_with_chatgpt_auth(chatgpt_auth()),
            &mut state.oauth_refresh_rejections,
        )
        .expect("backend");
        state.oauth_refresh_rejections.record_unauthorized(
            prompt().model.provider,
            backend_profile_identity(&backend).expect("identity"),
        );
        for request_id in [first, second] {
            state
                .handle_extension_data_result(ExtensionDataResult {
                    request_id,
                    result: payload.clone(),
                })
                .expect("read");
        }
        assert!(state.credential_admission.oauth_refreshes.is_empty());
        drain(runtime);
        assert!(runtime.state().prewarm_supervisor.is_empty());
        assert!(
            runtime
                .state()
                .unavailable_compact_identities
                .contains(&identity)
        );
        prepare_with(runtime, "real", payload);
        assert!(
            runtime
                .state()
                .credential_admission
                .oauth_refreshes
                .values()
                .next()
                .expect("flight")
                .forced
        );
    });
}

/// A newer publication can supersede both reads before a refresh-due reply
/// arrives. Neither consumer may exchange the old refresh token.
#[test]
fn superseded_prewarm_and_compact_settle_without_oauth() {
    with_runtime(|runtime| {
        let held = reply(String::new(), true).result;
        sync_read(runtime, held.clone(), true);
        let handle = runtime.handle();
        let first = ordinary_prewarm(runtime);
        let state = runtime.state_mut();
        let identity = state.compact_profile_identities[&prompt().model];
        state
            .reconcile_unavailable_compact_route(identity, &handle)
            .expect("discover");
        let second = state
            .credential_admission
            .admissions
            .back()
            .expect("compact")
            .request_id
            .clone()
            .expect("read");
        // The new record extends expiry but still references the same bearer.
        sync_read(runtime, reply(String::new(), false).result, false);
        let state = runtime.state_mut();
        for request_id in [first, second] {
            state
                .handle_extension_data_result(ExtensionDataResult {
                    request_id,
                    result: held.clone(),
                })
                .expect("late reply");
        }
        assert!(state.credential_admission.oauth_refreshes.is_empty());
        drain(runtime);
        let state = runtime.state();
        assert!(state.credential_admission.admissions.is_empty());
        assert!(state.prewarm_supervisor.is_empty());
        assert!(state.unavailable_compact_identities.contains(&identity));
    });
}

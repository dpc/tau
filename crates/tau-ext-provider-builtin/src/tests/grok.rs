//! Offline native Grok profile and admission oracles; never contact xAI.

use tau_proto::TokenCount;
use tau_provider_grok::credential::{Credential, Error};
use tau_provider_grok::oauth::TokenResponse;

use super::*;
use crate::grok::RetryIdentity;
use crate::openai_tests::cache_refresh_admission_tests::with_runtime;
use crate::openai_tests::finite_attempt::initial_preparation;

/// Credential-free fixture includes unknown future selectors without guessing.
fn settings() -> Vec<u8> {
    br#"{"kind":"grok","models":[{"id":"grok-4.7","context_window":500000,
        "function_tools":true,"reasoning_efforts":["low","high","future"]}],
        "credential":{"kind":"grok_oauth","identity":"0123456789abcdef0123456789abcdef"}}"#
        .to_vec()
}

/// Synthetic grant with an independently validated subject.
pub(crate) fn credential(access: &str, now: u64) -> Credential {
    subject_credential(access, "subject-a", now)
}

fn subject_credential(access: &str, subject: &str, now: u64) -> Credential {
    Credential::from_login(
        TokenResponse {
            access_token: access.to_owned(),
            refresh_token: Some(format!("refresh-{access}")),
            expires_in: Some(3600),
        },
        subject.to_owned(),
        now,
    )
    .expect("credential")
}

/// Keep the client registration fixed while changing login or bearer.
pub(crate) fn login_profiles(access: &str, subject: &str) -> BuiltinProviderProfiles {
    profiles(&subject_credential(access, subject, now_ms()))
}

/// Parse and hydrate through the same closed settings and Secret machinery.
fn profiles(credential: &Credential) -> BuiltinProviderProfiles {
    named_profiles(credential, ProviderName::new("grok"))
}

fn named_profiles(credential: &Credential, provider: ProviderName) -> BuiltinProviderProfiles {
    let (profile, reference) = parse_settings_profile(&settings()).expect("settings");
    let mut profiles = BuiltinProviderProfiles {
        providers: BTreeMap::from([(provider.clone(), profile)]),
        credentials: BTreeMap::from([(provider, reference)]),
        missing_logins: Default::default(),
    };
    hydrate_profile_credentials_with(&mut profiles, |_| {
        Ok(tau_proto::ExtensionDataValue::ReadFile {
            contents: credential.encode(),
        })
    });
    profiles
}

/// Queue one exact hydrated generation without starting a network worker.
pub(crate) fn stage(
    runtime: &mut ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>,
    id: &str,
    credential: &Credential,
) -> Option<grok_runtime::Key> {
    stage_generation(runtime, id, credential, blake3::hash(&credential.encode()))
}

/// Preserve exact storage bytes when a fixture adopts noncanonical JSON.
pub(crate) fn stage_generation(
    runtime: &mut ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>,
    id: &str,
    credential: &Credential,
    generation: blake3::Hash,
) -> Option<grok_runtime::Key> {
    stage_named(runtime, id, credential, generation, "grok")
}

fn stage_named(
    runtime: &mut ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>,
    id: &str,
    credential: &Credential,
    generation: blake3::Hash,
    name: &str,
) -> Option<grok_runtime::Key> {
    let mut prompt = minimal_prompt();
    prompt.model = format!("{name}/grok-4.7").parse().expect("model");
    runtime
        .credential_admission
        .admissions
        .push_back(PendingPromptAdmission {
            observation_seq: 0,
            kind: PendingPromptAdmissionKind::Preparation(initial_preparation(&prompt, id)),
            profiles: named_profiles(credential, ProviderName::new(name)),
            request_id: Some(id.to_owned()),
            observations: Some(BTreeMap::from([(
                ProviderName::new(name),
                CredentialObservation::Contents(generation),
            )])),
            grok_refresh: None,
            oauth_refresh: None,
            oauth_forced: false,
            receipt_observation: None,
        });
    runtime.stage_grok_refresh(id);
    runtime
        .credential_admission
        .admissions
        .back()
        .expect("admission")
        .grok_refresh
        .clone()
}

/// Settings and Debug omit bearer material; native and generic slots cannot
/// mix.
#[test]
fn grok_profile_keeps_credentials_separate_and_declares_exact_snapshot() {
    let profiles = profiles(&credential("secret-access-canary", now_ms()));
    let profile = &profiles.providers[&ProviderName::new("grok")];
    let encoded = serde_json::to_string(profile).expect("serialize");
    assert!(!encoded.contains("secret-access-canary"));
    assert!(!format!("{profile:?}").contains("secret-access-canary"));
    let models = models_for_profiles(&profiles);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.to_string(), "grok/grok-4.7");
    assert!(models[0].supports_standalone_compaction);
    assert!(!models[0].supports_compaction);
    assert!(models[0].cache_policy.is_none());
    assert_eq!(models[0].context_window, TokenCount::new(500_000));
    for replacement in ["oauth", "api_key", "none"] {
        let wrong = String::from_utf8(settings())
            .expect("UTF-8")
            .replace("grok_oauth", replacement);
        assert!(parse_settings_profile(wrong.as_bytes()).is_err());
    }
}

/// Missing local credentials withdraw models and give an actionable login path.
#[test]
fn grok_missing_secret_withdraws_models_and_login_restores_them() {
    let mut snapshot = profiles(&credential("old", now_ms()));
    hydrate_profile_credentials_with(&mut snapshot, |_| {
        Err(tau_client::ExtensionDataRpcError::Harness {
            kind: tau_proto::ExtensionDataErrorKind::NotFound,
            message: "missing".to_owned(),
        })
    });
    assert!(models_for_profiles(&snapshot).is_empty());
    assert!(snapshot.missing_login(&ProviderName::new("grok")));
    assert_eq!(
        models_for_profiles(&profiles(&credential("new", now_ms()))).len(),
        1
    );
}

/// Same-generation waiters join; failure suppresses consumed-generation reuse,
/// while an explicit fresh login can enter independently.
#[test]
fn grok_refresh_coalesces_and_failed_generation_requires_new_login() {
    let mut runtime = observation_test_runtime();
    runtime.diagnostics.receipt.suppress_oauth_worker = true;
    let old = credential("old", 0);
    let key = stage(&mut runtime, "a", &old).expect("expired flight");
    assert!(stage(&mut runtime, "b", &old).as_ref() == Some(&key));
    runtime.credential_admission.admissions.pop_front();
    runtime.cancel_unobserved_grok_refreshes();
    assert!(!runtime.credential_admission.grok.is_idle());
    runtime.finish_grok_refresh(key, None, None, Err(Error::PublicationUnknown));
    assert!(runtime.credential_admission.grok.is_idle());
    assert!(
        runtime.credential_admission.admissions[0]
            .profiles
            .missing_login(&ProviderName::new("grok"))
    );
    assert!(stage(&mut runtime, "c", &old).is_none());
    let fresh = credential("fresh", now_ms());
    assert!(stage(&mut runtime, "d", &fresh).is_none());
    let last = runtime
        .credential_admission
        .admissions
        .back()
        .expect("fresh admission");
    assert!(
        resolve_prompt_backend_without_refresh(
            &last.kind.model().clone(),
            &mut last.profiles.clone(),
            &mut OAuthRefreshRejectionCache::default(),
        )
        .is_some()
    );
}

#[test]
fn grok_aliases_share_one_refresh_and_recover_unused_401_grants() {
    for expired in [false, true] {
        let mut runtime = observation_test_runtime();
        runtime.diagnostics.receipt.suppress_oauth_worker = true;
        let old = credential("old", if expired { 0 } else { now_ms() });
        let generation = blake3::hash(&old.encode());
        let selected = profiles(&old);
        let BuiltinProviderProfile::Grok(profile) = &selected.providers[&ProviderName::new("grok")]
        else {
            panic!("native profile")
        };
        let identity = grok_profile_identity(profile);
        if !expired {
            for name in ["grok", "alias"] {
                runtime
                    .oauth_refresh_rejections
                    .record_unauthorized(ProviderName::new(name), identity);
            }
            let key = stage(&mut runtime, "first", &old).expect("forced");
            assert!(
                stage_named(&mut runtime, "joined", &old, generation, "alias").as_ref()
                    == Some(&key)
            );
            runtime.credential_admission.admissions.clear();
            runtime.cancel_unobserved_grok_refreshes();
            runtime.finish_grok_refresh(key, None, None, Err(Error::Canceled));
            for name in ["grok", "alias"] {
                let provider = ProviderName::new(name);
                assert!(
                    runtime
                        .oauth_refresh_rejections
                        .is_unauthorized(&provider, identity)
                );
                assert!(
                    !runtime
                        .oauth_refresh_rejections
                        .unauthorized_exhausted(&provider, identity)
                );
            }
        }
        let key = stage(&mut runtime, "a", &old).expect("one exchange");
        assert!(stage_named(&mut runtime, "b", &old, generation, "alias").as_ref() == Some(&key));
        let next = credential("winner", now_ms());
        let winner = blake3::hash(&next.encode());
        runtime.finish_grok_refresh(key, None, Some(winner), Ok(next.clone()));
        assert!(runtime.credential_admission.grok.is_idle());
        for admission in &runtime.credential_admission.admissions {
            let provider = &admission.kind.model().provider;
            let BuiltinProviderProfile::Grok(profile) = &admission.profiles.providers[provider]
            else {
                panic!("native profile")
            };
            assert!(profile.credential.as_ref() == Some(&next));
            assert_eq!(
                admission.observations.as_ref().expect("winner")[provider],
                CredentialObservation::Contents(winner)
            );
            assert!(!admission.oauth_forced);
        }
        if !expired {
            assert!(stage(&mut runtime, "spent", &old).is_none());
            assert!(
                runtime
                    .credential_admission
                    .admissions
                    .back()
                    .expect("spent")
                    .profiles
                    .missing_login(&ProviderName::new("grok"))
            );
        }
    }
}

#[test]
fn grok_401_overtaking_settled_prompt_forces_one_refresh_before_admission() {
    with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        let old = credential("settled", now_ms());
        assert!(stage(state, "settled", &old).is_none());
        let admission = &mut state.credential_admission.admissions[0];
        admission.request_id = None;
        let provider = admission.kind.model().provider.clone();
        let BuiltinProviderProfile::Grok(profile) = &admission.profiles.providers[&provider] else {
            panic!("native profile")
        };
        state
            .oauth_refresh_rejections
            .record_unauthorized(provider, grok_profile_identity(profile));
        state.drain_prompt_admissions(&handle).expect("restage");
        let key = state.credential_admission.admissions[0]
            .grok_refresh
            .clone()
            .expect("forced refresh");
        let next = credential("winner", now_ms());
        state.finish_grok_refresh(key, None, Some(blake3::hash(&next.encode())), Ok(next));
        state.drain_prompt_admissions(&handle).expect("admit");
        assert!(state.credential_admission.admissions.is_empty());
        assert!(state.credential_admission.grok.is_idle());
    });
}

/// Every waiter observes only the validated authoritative winner, including
/// those that joined after the canonical 401 was already consumed.
#[test]
fn grok_forced_refresh_joins_once_and_rejects_unchanged_bearer() {
    for same_bearer in [false, true] {
        let mut runtime = observation_test_runtime();
        runtime.diagnostics.receipt.suppress_oauth_worker = true;
        let old = credential("old", now_ms());
        let selected = profiles(&old);
        let BuiltinProviderProfile::Grok(profile) = &selected.providers[&ProviderName::new("grok")]
        else {
            panic!("native profile")
        };
        let identity = backend_profile_identity(&PromptBackend::Grok {
            profile: Arc::new(profile.clone()),
            model_index: 0,
        })
        .expect("identity");
        runtime
            .oauth_refresh_rejections
            .record_unauthorized(ProviderName::new("grok"), identity);
        let key = stage(&mut runtime, "first", &old).expect("forced flight");
        assert!(stage(&mut runtime, "second", &old).as_ref() == Some(&key));
        assert!(
            runtime
                .credential_admission
                .admissions
                .iter()
                .all(|admission| admission.oauth_forced)
        );
        let next = credential(if same_bearer { "old" } else { "new" }, now_ms());
        runtime.finish_grok_refresh(key, None, Some(blake3::hash(&next.encode())), Ok(next));
        for admission in &runtime.credential_admission.admissions {
            assert_eq!(
                admission
                    .profiles
                    .providers
                    .contains_key(&ProviderName::new("grok")),
                !same_bearer
            );
            assert_eq!(
                models_for_profiles(&admission.profiles).is_empty(),
                same_bearer
            );
            assert!(admission.grok_refresh.is_none());
        }
    }
}

/// A retained canceled flight must finish before its live newcomer restages;
/// already-consumed unauthorized authority stays with that waiter.
#[test]
fn grok_canceled_flight_newcomer_restages_without_false_logout() {
    for forced in [false, true] {
        let mut runtime = observation_test_runtime();
        runtime.diagnostics.receipt.suppress_oauth_worker = true;
        let old = credential("old", if forced { now_ms() } else { 0 });
        if forced {
            let selected = profiles(&old);
            let BuiltinProviderProfile::Grok(profile) =
                &selected.providers[&ProviderName::new("grok")]
            else {
                panic!("native profile");
            };
            runtime.oauth_refresh_rejections.record_unauthorized(
                ProviderName::new("grok"),
                backend_profile_identity(&PromptBackend::Grok {
                    profile: Arc::new(profile.clone()),
                    model_index: 0,
                })
                .expect("identity"),
            );
        }
        let key = stage(&mut runtime, "canceled", &old).expect("flight");
        runtime.credential_admission.admissions.clear();
        runtime.cancel_unobserved_grok_refreshes();
        assert!(stage(&mut runtime, "newcomer", &old).as_ref() == Some(&key));
        runtime.credential_admission.admissions[0].request_id = None;
        runtime.finish_grok_refresh(key.clone(), None, None, Err(Error::Canceled));
        let admission = &runtime.credential_admission.admissions[0];
        assert!(admission.grok_refresh.as_ref() == Some(&key));
        assert_eq!(admission.oauth_forced, forced);
        assert!(!admission.profiles.missing_login(&ProviderName::new("grok")));
        assert!(!runtime.credential_admission.grok.is_idle());
        let next = credential("rotated", now_ms());
        runtime.finish_grok_refresh(key, None, Some(blake3::hash(&next.encode())), Ok(next));
        let admission = &runtime.credential_admission.admissions[0];
        assert!(admission.grok_refresh.is_none());
        assert_eq!(models_for_profiles(&admission.profiles).len(), 1);
    }
}

/// Preserving omitted expiry is not authority to exchange an expired saved
/// replacement repeatedly; a fresh login remains usable.
#[test]
fn grok_expired_saved_replacement_is_suppressed() {
    let mut runtime = observation_test_runtime();
    runtime.diagnostics.receipt.suppress_oauth_worker = true;
    let key = stage(&mut runtime, "original", &credential("old", 0)).expect("flight");
    let replacement = credential("replacement-with-preserved-expiry", 0);
    runtime.finish_grok_refresh(
        key,
        None,
        Some(blake3::hash(&replacement.encode())),
        Ok(replacement.clone()),
    );
    assert!(
        runtime.credential_admission.admissions[0]
            .profiles
            .missing_login(&ProviderName::new("grok"))
    );
    for id in ["next", "again"] {
        assert!(stage(&mut runtime, id, &replacement).is_none());
        assert!(
            runtime
                .credential_admission
                .admissions
                .back()
                .expect("admission")
                .profiles
                .missing_login(&ProviderName::new("grok"))
        );
    }
    assert!(runtime.credential_admission.grok.is_idle());
}

/// Native image declarations distinguish ordinary image input from opt-in tool
/// output; invalid combinations never publish.
#[test]
fn grok_image_modalities_follow_exact_native_flags() {
    use tau_proto::InputModality;
    for image_input in [false, true] {
        for native_tool_images in [false, true] {
            for function_tools in [false, true] {
                let mut snapshot = profiles(&credential("current", now_ms()));
                let BuiltinProviderProfile::Grok(profile) = snapshot
                    .providers
                    .get_mut(&ProviderName::new("grok"))
                    .expect("profile")
                else {
                    panic!("native profile");
                };
                profile.models[0].image_input = image_input;
                profile.models[0].native_tool_images = native_tool_images;
                profile.models[0].function_tools = function_tools;
                if native_tool_images && (!image_input || !function_tools) {
                    assert!(profile.validate().is_err());
                    continue;
                }
                profile.validate().expect("valid capabilities");
                let models = models_for_profiles(&snapshot);
                if image_input {
                    assert_eq!(
                        models[0].input_modalities,
                        [InputModality::Text, InputModality::Image]
                    );
                }
                if native_tool_images {
                    assert_eq!(
                        models[0].tool_result_modalities,
                        [InputModality::Text, InputModality::Image]
                    );
                }
                assert_eq!(
                    models[0].input_modalities.contains(&InputModality::Image),
                    image_input
                );
                assert_eq!(
                    models[0]
                        .tool_result_modalities
                        .contains(&InputModality::Image),
                    native_tool_images
                );
            }
        }
    }
}

/// The logical automatic retry pin permits bearer rotation but rejects another
/// validated subject or OAuth registration.
#[test]
fn grok_automatic_retry_keeps_subject_and_registration_pin() {
    let backend = |record: Credential| {
        let snapshot = profiles(&record);
        let BuiltinProviderProfile::Grok(profile) = &snapshot.providers[&ProviderName::new("grok")]
        else {
            panic!("native profile");
        };
        PromptBackend::Grok {
            profile: Arc::new(profile.clone()),
            model_index: 0,
        }
    };
    let initial = backend(credential("initial", now_ms()));
    let pins = provider_episode_pins::ProviderEpisodePins {
        agent_id: tau_proto::AgentId::parse("agent").expect("agent"),
        failed_attempt: "grok-retry-pin".parse().expect("prompt"),
        chatgpt: None,
        grok: RetryIdentity::from_backend(&initial),
    };
    assert!(pins.matches(&backend(credential("rotated", now_ms()))));
    let mut other_subject =
        serde_json::to_value(credential("other-login", now_ms())).expect("record");
    other_subject["subject"] = serde_json::json!("subject-b");
    assert!(
        !pins.matches(&backend(
            Credential::decode(
                &tau_provider::credential_codec::encode(&other_subject).expect("bytes")
            )
            .expect("other subject")
        ))
    );
    let mut other_registration = profiles(&credential("same-subject", now_ms()));
    let BuiltinProviderProfile::Grok(profile) = other_registration
        .providers
        .get_mut(&ProviderName::new("grok"))
        .expect("profile")
    else {
        panic!("native profile");
    };
    profile.client_id = "another-client".to_owned();
    assert!(!pins.matches(&PromptBackend::Grok {
        profile: Arc::new(profile.clone()),
        model_index: 0
    }));
}

/// Pre-exchange generation handoff carries consumed 401 authority only while
/// the authoritative generation still contains the rejected bearer.
#[test]
fn grok_generation_handoff_preserves_only_unchanged_bearer_refresh_authority() {
    for same_bearer in [false, true] {
        let mut runtime = observation_test_runtime();
        runtime.diagnostics.receipt.suppress_oauth_worker = true;
        let old = credential("old", now_ms());
        let selected = profiles(&old);
        let BuiltinProviderProfile::Grok(profile) = &selected.providers[&ProviderName::new("grok")]
        else {
            panic!("native profile");
        };
        runtime.oauth_refresh_rejections.record_unauthorized(
            ProviderName::new("grok"),
            backend_profile_identity(&PromptBackend::Grok {
                profile: Arc::new(profile.clone()),
                model_index: 0,
            })
            .expect("identity"),
        );
        let key = stage(&mut runtime, "old", &old).expect("forced flight");
        let mut next = serde_json::to_value(&old).expect("record");
        next["refresh_token"] = serde_json::json!("new-refresh");
        if !same_bearer {
            next["access_token"] = serde_json::json!("new-access");
        }
        let bytes = tau_provider::credential_codec::encode(&next).expect("bytes");
        runtime.finish_grok_generation_changed(
            key,
            Credential::decode(&bytes).expect("new generation"),
            blake3::hash(&bytes),
        );
        let admission = &runtime.credential_admission.admissions[0];
        assert_eq!(admission.oauth_forced, same_bearer);
        assert_eq!(admission.grok_refresh.is_some(), same_bearer);
        assert!(!admission.profiles.missing_login(&ProviderName::new("grok")));
    }
}

/// A late 401 joins an expiry flight, possibly through another profile name.
fn join_rejected(
    runtime: &mut ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>,
    old: &Credential,
    key: &grok_runtime::Key,
) -> BackendProfileIdentity {
    let provider = ProviderName::new("grok");
    let selected = profiles(old);
    let BuiltinProviderProfile::Grok(profile) = &selected.providers[&provider] else {
        panic!("native profile")
    };
    let identity = grok_profile_identity(profile);
    runtime
        .oauth_refresh_rejections
        .record_unauthorized(provider, identity);
    assert!(stage(runtime, "rejected", old).as_ref() == Some(key));
    identity
}

#[test]
fn grok_late_401_restages_earlier_expiry_waiter_on_same_bearer() {
    let mut runtime = observation_test_runtime();
    runtime.diagnostics.receipt.suppress_oauth_worker = true;
    let old = credential("old", 0);
    let key = stage(&mut runtime, "expiry", &old).expect("expiry flight");
    let identity = join_rejected(&mut runtime, &old, &key);
    let next = credential("old", now_ms());
    let generation = blake3::hash(&next.encode());
    runtime.finish_grok_generation_changed(key.clone(), next.clone(), generation);

    let admissions = &runtime.credential_admission.admissions;
    let shared = admissions[0].grok_refresh.clone().expect("forced handoff");
    assert!(shared != key);
    assert!(admissions[1].grok_refresh.as_ref() == Some(&shared));
    let provider = ProviderName::new("grok");
    assert!(
        runtime
            .oauth_refresh_rejections
            .unauthorized_exhausted(&provider, identity)
    );
    runtime.finish_grok_refresh(shared, None, Some(generation), Ok(next));
    assert!(runtime.credential_admission.grok.is_idle());
    for admission in &runtime.credential_admission.admissions {
        assert!(admission.profiles.missing_login(&provider));
    }
}

#[test]
fn grok_late_401_survives_joiner_leaving_canceled_flight() {
    let mut runtime = observation_test_runtime();
    runtime.diagnostics.receipt.suppress_oauth_worker = true;
    let old = credential("old", 0);
    let key = stage(&mut runtime, "seed", &old).expect("seed flight");
    runtime.credential_admission.admissions.clear();
    runtime.cancel_unobserved_grok_refreshes();
    assert!(stage(&mut runtime, "expiry", &old).as_ref() == Some(&key));
    join_rejected(&mut runtime, &old, &key);
    runtime.credential_admission.admissions.pop_back();
    runtime.cancel_unobserved_grok_refreshes();
    runtime.finish_grok_refresh(key.clone(), None, None, Err(Error::Canceled));

    let survivor = &runtime.credential_admission.admissions[0];
    assert!(survivor.grok_refresh.as_ref() == Some(&key));
    assert!(survivor.oauth_forced);
    let next = credential("winner", now_ms());
    runtime.finish_grok_refresh(key, None, Some(blake3::hash(&next.encode())), Ok(next));
    assert_eq!(
        models_for_profiles(&runtime.credential_admission.admissions[0].profiles).len(),
        1
    );
}

#[test]
fn grok_generation_handoff_returns_only_matching_orphan_grants() {
    for same in [true, false] {
        let mut runtime = observation_test_runtime();
        runtime.diagnostics.receipt.suppress_oauth_worker = true;
        let old = credential("old", 0);
        let key = stage_named(
            &mut runtime,
            "expiry",
            &old,
            blake3::hash(&old.encode()),
            "alias",
        )
        .expect("alias flight");
        let identity = join_rejected(&mut runtime, &old, &key);
        runtime.credential_admission.admissions.pop_back();
        runtime.cancel_unobserved_grok_refreshes();
        let next = credential(if same { "old" } else { "new" }, now_ms());
        runtime.finish_grok_generation_changed(key, next.clone(), blake3::hash(&next.encode()));

        let alias = &runtime.credential_admission.admissions[0];
        assert!(alias.grok_refresh.is_none());
        assert!(!alias.oauth_forced);
        assert_eq!(models_for_profiles(&alias.profiles).len(), 1);
        let provider = ProviderName::new("grok");
        assert_eq!(
            runtime
                .oauth_refresh_rejections
                .unauthorized_exhausted(&provider, identity),
            !same
        );
        assert_eq!(stage(&mut runtime, "returning", &next).is_some(), same);
        assert!(
            runtime
                .oauth_refresh_rejections
                .unauthorized_exhausted(&provider, identity)
        );
    }
}

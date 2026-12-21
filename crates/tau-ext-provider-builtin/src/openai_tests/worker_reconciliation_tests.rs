//! Worker completion reconciliation through the real drain and protocol writer.

use tau_client::TauExtensionRunner;

use super::*;

/// Concrete profile loader for a runtime with no provider or Secret I/O.
type TestRuntime =
    ManualExtensionRuntime<ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>>;

/// Supplies a locally usable synthetic profile without a stored credential.
fn profiles(_: Option<&ProviderName>) -> BuiltinProviderProfiles {
    profiles_with_chatgpt_auth(chatgpt_auth())
}

/// Runs queued worker messages against a live protocol writer without spawning
/// provider workers or refresh timers.
fn with_runtime(test: impl FnOnce(&mut TestRuntime)) -> Vec<HarnessInputMessage> {
    let input = BlockingInput::default();
    input.push(encode_frames(&[]));
    let output = SharedWriter::default();
    let extension = ProviderExtension::new(
        Arc::new(Mutex::new(BuiltinProviderProfiles::default())),
        Some(BuiltinProviderProfiles::default()),
    );
    let mut runtime = TauExtensionRunner::new(extension)
        .start_manual_loop_with_state(input.clone(), output.clone(), |_| {
            let mut state = crate::tests::observation_test_runtime();
            state.load_prompt_profiles = profiles;
            state
        })
        .expect("configured runtime");
    test(&mut runtime);
    input.close();
    runtime.finish().expect("finish runtime");
    decode_frames(&output.bytes())
}

/// Seed the same model ownership as startup without issuing Secret RPCs.
fn seed_publication(
    state: &mut ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>,
    profiles: &BuiltinProviderProfiles,
) {
    let models = models_for_profiles(profiles);
    state
        .compact_profile_identities
        .extend(compact_route::published_identities(profiles, &models));
    state.declared.models = Some(models);
    state.declared.credential_observations = Some(BTreeMap::new());
}

/// Duplicate and stale native-route failures must not republish declarations or
/// stop the drain before later completions release their worker slots.
#[test]
fn compact_downgrade_deduplicates_and_keeps_draining() {
    let frames = with_runtime(|runtime| {
        let mut selected = profiles(None);
        let Some(PromptBackend::Responses(config)) = resolve_prompt_backend_without_refresh(
            &prompt().model,
            &mut selected,
            &mut OAuthRefreshRejectionCache::default(),
        ) else {
            panic!("fixture route")
        };
        let identity = config.inference_identity();
        let stale = InferenceProfileIdentity::from_test_value(99);
        assert_ne!(identity, stale);
        let state = runtime.state_mut();
        seed_publication(state, &selected);
        state.active_prompts = 1;
        for identity in [identity, identity, stale] {
            state
                .worker_tx
                .send(WorkerMessage::CompactRouteUnavailable { identity })
                .expect("enqueue route observation");
        }
        state
            .worker_tx
            .send(WorkerMessage::PromptDone)
            .expect("done");
        let handle = runtime.handle();
        runtime
            .state_mut()
            .drain_workers_and_start_prompts(&handle)
            .expect("drain");
        assert_eq!(runtime.state().active_prompts, 0);
        assert_eq!(
            runtime.state().unavailable_compact_identities,
            HashSet::from([identity])
        );
    });
    let declarations = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderModelsDeclared(declaration)) if !declaration.models.is_empty() => {
                Some(declaration)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(declarations.len(), 1);
    assert!(declarations[0].models.iter().all(|model| {
        model.supports_standalone_compaction && model.standalone_compaction_threshold.is_none()
    }));
}

/// Neither successful nor failed stale quota fetches may publish after
/// rotation, steal the replacement fetch, or prevent subsequent worker
/// completion.
#[test]
fn stale_quota_completions_preserve_replacement_fetch_and_keep_draining() {
    let frames = with_runtime(|runtime| {
        let provider = ProviderName::new(CHATGPT_PROVIDER_NAME);
        let state = runtime.state_mut();
        state.quota.ensure_profile(provider.clone(), 1);
        let (epoch, sequence) = state.quota.begin_fetch(&provider).expect("old fetch");
        state.quota.ensure_profile(provider.clone(), 2);
        let (replacement_epoch, _) = state.quota.begin_fetch(&provider).expect("new fetch");
        state.active_prompts = 1;
        for result in [
            Ok(tau_provider_codex::FullQuotaSnapshot::default()),
            Err(tau_provider_codex::UsageFetchError::Runtime),
        ] {
            state
                .worker_tx
                .send(WorkerMessage::QuotaFetchFinished {
                    provider: provider.clone(),
                    profile_epoch: epoch.clone(),
                    fetch_start_sequence: sequence,
                    observed_at_unix_ms: UnixMillis::new(1),
                    result,
                })
                .expect("enqueue stale fetch");
        }
        state
            .worker_tx
            .send(WorkerMessage::PromptDone)
            .expect("done");
        let handle = runtime.handle();
        runtime
            .state_mut()
            .drain_worker_messages(&handle)
            .expect("drain");
        let state = runtime.state_mut();
        assert_eq!(state.active_prompts, 0);
        assert!(state.quota.epoch_matches(&provider, &replacement_epoch));
        assert!(state.quota.begin_fetch(&provider).is_none());
    });
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame),
        Some(
            Event::ProviderQuotaReplaceReported(_)
                | Event::ProviderQuotaPatchReported(_)
                | Event::ProviderQuotaClearReported(_)
        )
    )));
}

/// Standard and Lite on one account have distinct compact evidence but one
/// provider-wide admission epoch. Only credential rotation should reset pacing.
#[test]
fn mixed_codemode_isolates_compact_downgrade_without_resetting_admission() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        state.configuration.codemode = serde_json::from_value(serde_json::json!([
            {"model":"*/gpt-5.6-sol","mode":"exclusive"}
        ]))
        .expect("rules");
        let mut selected = state.load_all_profiles(&handle).expect("profiles");
        let mut prompt = prompt();
        prompt.model.model = ModelName::new("gpt-5.6-sol");
        let Some(PromptBackend::Responses(config)) = resolve_prompt_backend_without_refresh(
            &prompt.model,
            &mut selected,
            &mut OAuthRefreshRejectionCache::default(),
        ) else {
            panic!("fixture route")
        };
        assert!(config.mode().is_lite_compatibility());
        seed_publication(state, &selected);
        state
            .reconcile_unavailable_compact_route(config.inference_identity(), &handle)
            .expect("downgrade");
        state.drain_prompt_admissions(&handle).expect("discovery");
        for (id, model) in [
            ("one", "gpt-5.6-sol"),
            ("two", "gpt-5.6-luna"),
            ("three", "gpt-5.6-sol"),
            ("rotated", "gpt-5.6-sol"),
        ] {
            prompt.model.model = ModelName::new(model);
            if id == "rotated" {
                let BuiltinProviderProfile::Chatgpt(profile) = selected
                    .providers
                    .get_mut(&prompt.model.provider)
                    .expect("provider")
                else {
                    panic!("fixture")
                };
                profile.auth.access_token = "replacement".into();
            }
            state
                .finish_provider_preparation(
                    crate::tests::test_preparation(&prompt, id),
                    &mut selected,
                    None,
                    &handle,
                )
                .expect("admit");
        }
    });
    let models = frames
        .iter()
        .find_map(|frame| match input_event(frame) {
            Some(Event::ProviderModelsDeclared(declaration)) if !declaration.models.is_empty() => {
                Some(&declaration.models)
            }
            _ => None,
        })
        .expect("downgrade published");
    for (id, available) in [("gpt-5.6-sol", false), ("gpt-5.6-luna", true)] {
        let model = models
            .iter()
            .find(|model| model.id.model.as_str() == id)
            .expect("route");
        assert_eq!(model.standalone_compaction_threshold.is_some(), available);
    }
    let epochs: Vec<_> = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderAttemptAdmissionReported(report)) => Some(report.profile_epoch),
            _ => None,
        })
        .collect();
    assert_eq!(epochs, [1, 1, 1, 2]);
}

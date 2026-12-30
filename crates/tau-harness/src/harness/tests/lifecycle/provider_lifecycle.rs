//! Tests for provider lifecycle behavior.

use super::*;
use crate::agent::{ActivationDispatchState, OutputLengthContinuationState};
use crate::harness::HarnessSessionLaunchMode;

/// Provider debug captures must never select another durable session's path.
#[test]
fn provider_capture_rejects_another_existing_session() {
    let temp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let provider = harness
        .extensions
        .entries
        .iter()
        .find_map(|(connection_id, entry)| {
            (entry.kind == tau_proto::ClientKind::Provider && entry.state == ExtensionState::Ready)
                .then(|| connection_id.clone())
        })
        .expect("ready provider");
    let other_session_dir = harness.sessions_dir().join("s2");
    path_std_fs::create_dir_all(&other_session_dir).expect("other durable session");
    let capture = tau_proto::ProviderDebugCapture {
        session_id: test_session_id("s2"),
        attribution: tau_proto::ProviderCaptureAttribution::Prompt(
            tau_proto::AgentPromptId::parse("other-prompt").expect("prompt"),
        ),
        class: tau_proto::ProviderDebugCaptureClass::HttpSseResponse,
        zstd: vec![1, 2, 3],
    };

    assert_eq!(
        harness.provider_debug_capture_target(&provider, &capture),
        None
    );
    harness.handle_provider_debug_capture(&provider, capture);
    assert!(
        path_std_fs::read_dir(other_session_dir)
            .expect("other session remains readable")
            .next()
            .is_none(),
        "rejected capture must not write into another session"
    );
}

/// Ensures a failed direct provider prompt route unwinds in-flight prompt
/// bookkeeping and emits user-visible lifecycle diagnostics.
#[test]
fn provider_prompt_route_failure_clears_prompt_bookkeeping() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let model: tau_proto::ModelId = "test/model".into();
    h.provider_runtime
        .model_routes
        .insert(model.clone(), crate::test_connection_id("missing-provider"));
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(model);

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("route failure".to_owned()))
        .expect("dispatch checkpointed prompt");
    let agent_prompt_id = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptStarted(started) if started.model == "test/model".into() => {
                Some(started.agent_prompt_id)
            }
            _ => None,
        })
        .expect("compact prompt fact committed before route failure");

    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(agent_prompt_id.as_str())
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .models
            .contains_key(&agent_prompt_id)
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&agent_prompt_id)
    );
    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("agent still loaded");
    assert_eq!(conv.dispatch.in_flight_prompt, None);
    assert_eq!(conv.dispatch.last_prompt_id, None);
    assert!(matches!(conv.turn.turn_state, AgentTurnState::Idle));
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        0
    );

    let events = event_log_events(&h);
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ProviderResponseFinished(finished)
            if finished.agent_prompt_id == agent_prompt_id
                && finished.stop_reason == tau_proto::ProviderStopReason::Error
                && finished.output_items.is_empty()
    )));
    assert!(events.iter().all(|event| !matches!(
        event,
        Event::AgentPromptTerminated(terminated)
            if terminated.agent_prompt_id == agent_prompt_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::HarnessNotice(info)
            if info.message.contains("provider prompt route failed")
                && info.message.contains(agent_prompt_id.as_str())
    )));

    h.shutdown().expect("shutdown");
}

/// Losing the captured route after successor-owner commit must durably order
/// prompt-start before failure while never exposing the request to a provider.
#[test]
fn output_length_prompt_start_route_loss_terminalizes_before_provider_delivery() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "route-bound continuation".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let _interceptor = connect_test_tool(&mut h, "length-owner-interceptor");
    h.handle_extension_event(
        "length-owner-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register owner interceptor");
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("source length response");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "successor prompt-start is parked"
    );
    h.provider_runtime.model_routes.remove(&source.model);
    h.handle_extension_event(
        "length-owner-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release prompt-start after route loss");
    if h.runtime_io.publication.pending_intercept.is_some() {
        h.handle_extension_event(
            "length-owner-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release synthetic failure prompt-start");
    }

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events");
    let owner = records
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentInferenceDispatchStarted(owner)
                if owner.output_length_continuation.is_some() =>
            {
                Some(owner)
            }
            _ => None,
        })
        .expect("successor owner");
    let start_position = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentPromptStarted(started)
                    if started.agent_prompt_id == owner.agent_prompt_id
            )
        })
        .expect("synthetic prompt-start");
    let started = records
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentPromptStarted(started)
                if started.agent_prompt_id == owner.agent_prompt_id =>
            {
                Some(started)
            }
            _ => None,
        })
        .expect("synthetic prompt-start");
    assert_eq!(
        started.model_params,
        Some(source.model_params),
        "local route failure freezes the same requested and effective params the successor dispatch owned"
    );
    let failure_position = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == owner.agent_prompt_id
                        && matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                                ..
                            }
                        )
            )
        })
        .expect("route failure terminal");
    assert!(start_position < failure_position);
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == owner.agent_prompt_id
                        && matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                                ..
                            }
                        )
            ))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id
                        == tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id)
            ))
            .count(),
        1
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        1,
        "reserved successor never reaches provider delivery"
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&source_cid)
    );
    h.shutdown().expect("shutdown");
}

/// Failed-route Thinking preservation requires one exact output-length
/// successor identity across every runtime owner and projection.
#[test]
fn output_length_failed_route_thinking_preservation_requires_exact_identity() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "check route ownership".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("source length response");
    let successor = read_nth_prompt_created(&h, 1);
    let cid = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .get(&successor.agent_prompt_id)
        .cloned()
        .expect("successor prompt owner");

    assert!(matches!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id),
        Some(AgentTurnState::AgentThinking { agent_prompt_id })
            if agent_prompt_id == successor.agent_prompt_id
    ));

    let different_prompt = test_agent_prompt_id("different-successor");
    let (original_in_flight, original_output_length, original_activation, original_turn_state) = {
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        (
            agent.dispatch.in_flight_prompt.clone(),
            agent.turn.output_length_continuation.clone(),
            agent.dispatch.activation_dispatch.clone(),
            agent.turn.turn_state.clone(),
        )
    };

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .in_flight_prompt = Some(different_prompt.clone());
    assert!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id)
            .is_none()
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .in_flight_prompt = original_in_flight;

    if let OutputLengthContinuationState::Active(continuation) = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .output_length_continuation
    {
        continuation.plan.agent_prompt_id = different_prompt.clone();
    } else {
        panic!("expected active output-length continuation");
    }
    assert!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id)
            .is_none()
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .output_length_continuation = original_output_length.clone();

    if let ActivationDispatchState::DispatchUncertain {
        agent_prompt_id, ..
    } = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch
    {
        *agent_prompt_id = different_prompt;
    } else {
        panic!("expected uncertain successor dispatch");
    }
    assert!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id)
            .is_none()
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = original_activation;

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .turn_state = AgentTurnState::Idle;
    assert!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id)
            .is_none()
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .turn_state = original_turn_state;

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .output_length_continuation = OutputLengthContinuationState::None;
    assert!(
        h.failed_route_output_length_thinking(&cid, &successor.agent_prompt_id)
            .is_none()
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .output_length_continuation = original_output_length;

    h.shutdown().expect("shutdown");
}

/// Proves normal startup propagates a redacted snapshot error and launches no
/// configured process when a raw value is not Unicode.
#[cfg(unix)]
#[test]
fn raw_secret_source_error_prevents_provider_start() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    use std::process::Command;

    if std::env::var_os("TAU_RAW_SECRET_STARTUP_TEST").is_some() {
        let tempdir = TempDir::new().expect("tempdir");
        // Any spawn attempt fails synchronously as ExtensionSpawn, so observing
        // SecretSource proves discovery stopped startup before that boundary.
        let missing_executable = format!("/tau-raw-secret-test-missing-{}", std::process::id());
        let config = Config {
            extensions: BTreeMap::from([(
                "raw-secret-observer".to_owned(),
                ExtensionConfig {
                    tool_prefix: None,
                    name: "raw-secret-observer".to_owned(),
                    command: missing_executable,
                    args: Vec::new(),
                    role: None,
                    component: None,
                    require: true,
                    startup_timeout: Duration::from_secs(1),
                    cwd: None,
                    config: serde_json::json!({}),
                    secrets: BTreeMap::new(),
                    extension_filesystem_isolation: Default::default(),
                    tau_state_access: TauStateAccess::ReadOnly,
                    tau_runtime_socket_access: TauRuntimeSocketAccess::Hidden,
                },
            )]),
            extension_startup_diagnostics: Vec::new(),
            harness_settings: HarnessSettings::built_in(),
            explicit_harness_config: false,
        };
        let mut initial_client_error_stream = None;
        let error = match Harness::start_with_admission(
            &config,
            tempdir.path().join("state"),
            tau_config::settings::TauDirs {
                config_dir: None,
                state_dir: Some(tempdir.path().join("runtime")),
            },
            "raw-secret-source",
            HarnessSessionLaunch {
                mode: HarnessSessionLaunchMode::New,
                storage_mode: crate::HarnessStorageMode::Durable,
            },
            HarnessStartupInputs {
                admission: (),
                exit_on_disconnect: false,
                initial_client: None,
                internal_tool_handlers: Vec::new(),
                environment: Some(tau_config::secret_sources::load_secret_sources()),
                extra_agents_dirs: Vec::new(),
                memory_only_agent_store: false,
                project_root: tempdir.path().canonicalize().expect("project root"),
                extension_stderr_mirror: None,
                before_session_init: None,
            },
            &mut initial_client_error_stream,
        ) {
            Ok(_) => panic!("raw secret source must fail startup"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                HarnessError::SecretSource(
                    tau_config::secret_sources::SecretSourceError::EnvironmentValueNotUnicode
                )
            ),
            "unexpected startup error: {error:?}"
        );
        assert!(!error.to_string().contains("startup-secret-value"));
        return;
    }

    let output = Command::new(std::env::current_exe().expect("current test executable"))
        .args(["--exact", RAW_SECRET_STARTUP_TEST, "--nocapture"])
        .env_clear()
        .env("TAU_RAW_SECRET_STARTUP_TEST", "1")
        .env(
            "TAU_SECRET_STARTUP",
            OsString::from_vec(b"startup-secret-value\xff".to_vec()),
        )
        .output()
        .expect("launch raw secret startup subprocess");
    assert!(
        output.status.success(),
        "raw secret startup subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Ensures malformed startup settings fail before even an injected provider
/// process starts, preventing built-in or configured fallback authority.
#[test]
fn malformed_settings_start_no_provider_process() {
    fn provider_must_not_start(_: UnixStream, _: UnixStream) -> Result<(), String> {
        INVALID_CONFIG_PROVIDER_STARTS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    INVALID_CONFIG_PROVIDER_STARTS.store(0, Ordering::SeqCst);
    let tempdir = TempDir::new().expect("tempdir");
    let config_dir = tempdir.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");
    std::fs::write(config_dir.join("harness.yaml"), "extensions: [malformed\n")
        .expect("write malformed config");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(tempdir.path().join("runtime")),
    };

    let result = Harness::new_with_provider(
        tempdir.path().join("state"),
        dirs,
        provider_must_not_start,
        Vec::new(),
        "invalid-config",
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
    );

    assert!(result.is_err(), "malformed settings must fail startup");
    assert_eq!(
        INVALID_CONFIG_PROVIDER_STARTS.load(Ordering::SeqCst),
        0,
        "startup must validate settings before launching a provider"
    );
}

/// Proves session-ephemeral and memory-only harnesses never turn Provider
/// attribution into a filesystem capture target.
#[test]
fn provider_capture_target_requires_durable_storage() {
    for (name, mode) in [
        ("ephemeral", crate::HarnessStorageMode::SessionEphemeral),
        ("memory", crate::HarnessStorageMode::MemoryOnly),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let harness = quiet_provider_harness_with_start_reason_and_storage_mode(
            temp.path(),
            tau_proto::SessionStartReason::Initial,
            mode,
        )
        .expect("harness");
        let provider = harness
            .extensions
            .entries
            .iter()
            .find_map(|(connection_id, entry)| {
                (entry.kind == tau_proto::ClientKind::Provider
                    && entry.state == ExtensionState::Ready)
                    .then(|| connection_id.clone())
            })
            .expect("ready provider");
        let capture = tau_proto::ProviderDebugCapture {
            session_id: test_session_id("s1"),
            attribution: tau_proto::ProviderCaptureAttribution::Prompt(
                tau_proto::AgentPromptId::parse("prompt").expect("prompt"),
            ),
            class: tau_proto::ProviderDebugCaptureClass::HttpSseRequest,
            zstd: vec![1],
        };
        assert!(
            harness
                .provider_debug_capture_target(&provider, &capture)
                .is_none(),
            "{name} storage must reject capture persistence"
        );
    }
}

/// Proves only a ready authenticated Provider with an existing attributed
/// durable-session root can select a capture target.
#[test]
fn provider_capture_target_rejects_unknown_or_unauthorized_attribution() {
    let temp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let provider = harness
        .extensions
        .entries
        .iter()
        .find_map(|(connection_id, entry)| {
            (entry.kind == tau_proto::ClientKind::Provider && entry.state == ExtensionState::Ready)
                .then(|| connection_id.clone())
        })
        .expect("ready provider");
    let capture = tau_proto::ProviderDebugCapture {
        session_id: test_session_id("s1"),
        attribution: tau_proto::ProviderCaptureAttribution::Prompt(
            tau_proto::AgentPromptId::parse("prompt").expect("prompt"),
        ),
        class: tau_proto::ProviderDebugCaptureClass::HttpSseRequest,
        zstd: vec![1],
    };

    harness
        .extensions
        .entries
        .get_mut(&provider)
        .expect("entry")
        .kind = tau_proto::ClientKind::Tool;
    assert!(
        harness
            .provider_debug_capture_target(&provider, &capture)
            .is_none()
    );
    let entry = harness
        .extensions
        .entries
        .get_mut(&provider)
        .expect("entry");
    entry.kind = tau_proto::ClientKind::Provider;
    entry.state = ExtensionState::Handshaking;
    assert!(
        harness
            .provider_debug_capture_target(&provider, &capture)
            .is_none()
    );
    harness
        .extensions
        .entries
        .get_mut(&provider)
        .expect("entry")
        .state = ExtensionState::Ready;
    let mut operation = capture.clone();
    operation.attribution = tau_proto::ProviderCaptureAttribution::CacheOperation(
        tau_proto::CacheOperationId::from_bytes([0xab; 16]),
    );
    assert!(
        harness
            .provider_debug_capture_target(&provider, &operation)
            .is_none(),
        "operation attribution cannot authorize raw captures"
    );
    operation.class = tau_proto::ProviderDebugCaptureClass::CacheDiagnostic;
    assert!(
        harness
            .provider_debug_capture_target(&provider, &operation)
            .is_some(),
        "authenticated durable scalar operation capture has no prompt requirement"
    );
    let unknown = tau_proto::ProviderDebugCapture {
        session_id: test_session_id("unknown"),
        ..capture
    };
    assert!(
        harness
            .provider_debug_capture_target(&provider, &unknown)
            .is_none()
    );
}

/// Proves a persistent Provider receives its exact settings snapshot so the
/// provider-only gate does not accidentally deny the authorized positive case.
#[test]
fn persistent_provider_configure_includes_settings_snapshot() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let settings = tau_config::settings::extension_provider_settings_dir_of(&sp, "provider-work")
        .expect("settings path");
    std::fs::create_dir_all(&settings).expect("settings directory");
    std::fs::write(settings.join("provider.json"), b"providers").expect("settings");
    let mut h = quiet_provider_harness(&sp).expect("start");
    h.config.provider_settings_snapshots.insert(
        "provider-work".to_owned(),
        BTreeMap::from([("provider.json".to_owned(), b"providers".to_vec())]),
    );

    let configure =
        configure_supervised_extension(&mut h, "provider-work", tau_proto::ClientKind::Provider);

    assert_eq!(
        configure.settings_files.get("provider.json"),
        Some(&b"providers".to_vec())
    );
}

/// Proves a memory-only provider receives the preloaded credential-free
/// settings needed to advertise the models used by prompt and tool previews.
#[test]
fn memory_only_provider_configure_receives_settings_snapshot() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let settings = tau_config::settings::extension_provider_settings_dir_of(&sp, "provider-memory")
        .expect("settings path");
    std::fs::create_dir_all(&settings).expect("stale settings directory");
    std::fs::write(settings.join("provider.json"), b"must-not-cross").expect("stale settings");
    let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
        &sp,
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::MemoryOnly,
    )
    .expect("memory-only harness");
    h.config.provider_settings_snapshots.insert(
        "provider-memory".to_owned(),
        BTreeMap::from([("provider.json".to_owned(), b"preview-settings".to_vec())]),
    );

    let configure =
        configure_supervised_extension(&mut h, "provider-memory", tau_proto::ClientKind::Provider);

    assert_eq!(
        configure.settings_files["provider.json"],
        b"preview-settings".to_vec()
    );
}

/// Proves memory-only startup snapshots settings and suppresses credential
/// resolution and materialization.
#[test]
fn memory_only_provider_snapshot_omits_named_declaration_value() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    std::fs::create_dir_all(state.join("secrets")).expect("source root");
    std::fs::write(state.join("secrets/provider_key.yaml"), "must-not-cross").expect("source");
    let config =
        builtin_provider_startup_config(Some(tau_config::settings::ExtensionSecretEntry {
            optional: false,
        }));
    let snapshot = provider_startup::snapshot_memory_only_provider_settings(&config, None, &state)
        .expect("memory-only provider snapshot");
    let resolved = Harness::resolve_startup_extension_secrets(
        &config,
        &state,
        &SecretSources::default(),
        &snapshot.bound_names,
    )
    .expect("memory-only secret suppression");
    assert!(resolved.secrets["provider-work"].is_empty());
    let mut harness = quiet_provider_harness(state.join("harness")).expect("harness");

    let configure = configure_supervised_extension(
        &mut harness,
        "provider-work",
        tau_proto::ClientKind::Provider,
    );

    assert!(configure.settings_files.is_empty());
    assert!(configure.secrets.is_empty());
    assert!(
        !state
            .join(
                "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json"
            )
            .exists()
    );
}

/// Proves startup materialization, source selection, and Configure all use one
/// settings generation retained after the instance lifecycle lock is released.
#[test]
fn provider_startup_retains_materialized_settings_snapshot() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    let original = named_provider_settings();
    std::fs::write(settings.join("deepseek.json"), &original).expect("settings");
    std::fs::create_dir_all(state.join("secrets")).expect("source root");
    std::fs::write(state.join("secrets/provider_key.yaml"), " first-key \n").expect("source");

    let ProviderStartupSnapshot {
        settings: snapshots,
        bound_names,
        diagnostics,
        ..
    } = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(Some(tau_config::settings::ExtensionSecretEntry {
            optional: false,
        })),
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("startup snapshot");

    std::fs::write(
        settings.join("deepseek.json"),
        br#"{"changed":"after-snapshot"}"#,
    )
    .expect("concurrent replacement");
    let mut harness = quiet_provider_harness(state.join("configure-state")).expect("harness");
    harness.config.provider_settings_snapshots = snapshots;
    let configure = configure_supervised_extension(
        &mut harness,
        "provider-work",
        tau_proto::ClientKind::Provider,
    );
    assert_eq!(
        configure.settings_files["deepseek.json"], original,
        "Configure must use the generation that authorized materialization"
    );
    assert!(bound_names["provider-work"].contains("provider_key"));
    assert!(diagnostics.is_empty());
    let record: serde_json::Value = ciborium::from_reader(
        std::fs::read(state.join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json",
        ))
        .expect("materialized record")
        .as_slice(),
    )
    .expect("typed record");
    assert_eq!(record["value"], "first-key");
}

/// Proves portable config symlinks and strict mutable state form one
/// deterministic disjoint startup snapshot.
#[cfg(unix)]
#[test]
fn provider_startup_merges_config_symlink_and_state_profiles() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let deployed = temp.path().join("nix-store-profile.json");
    std::fs::write(&deployed, br#"{"portable":true}"#).expect("portable profile");
    std::fs::set_permissions(&deployed, Permissions::from_mode(0o444))
        .expect("read-only deployment");
    let config = temp.path().join("config");
    let config_profiles = config.join("providers/provider-work");
    std::fs::create_dir_all(&config_profiles).expect("config root");
    symlink(&deployed, config_profiles.join("portable.json")).expect("leaf profile symlink");
    let state_profiles =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("state profiles");
    std::fs::create_dir_all(&state_profiles).expect("state profile root");
    std::fs::write(state_profiles.join("local.json"), br#"{"local":true}"#).expect("state profile");
    let mut startup = builtin_provider_startup_config(None);
    startup
        .extensions
        .get_mut("provider-work")
        .expect("provider")
        .component = None;

    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &startup,
        Some(&config),
        &state,
        &SecretSources::default(),
    )
    .expect("merged startup snapshot");

    assert_eq!(
        snapshot.settings["provider-work"]
            .keys()
            .collect::<Vec<_>>(),
        vec!["local.json", "portable.json"]
    );
}

/// Proves broken and non-regular config profile targets fail with source-aware
/// diagnostics instead of being skipped.
#[cfg(unix)]
#[test]
fn provider_startup_rejects_unusable_config_symlink_targets() {
    use std::os::unix::fs::symlink;

    for non_regular in [false, true] {
        let temp = TempDir::new().expect("tempdir");
        let state = temp.path().join("state");
        let config = temp.path().join("config");
        let profiles = config.join("providers/provider-work");
        std::fs::create_dir_all(&profiles).expect("profiles");
        let target = temp.path().join("target");
        if non_regular {
            std::fs::create_dir(&target).expect("directory target");
        }
        symlink(&target, profiles.join("bad.json")).expect("profile symlink");

        let error = provider_startup::snapshot_memory_only_provider_settings(
            &builtin_provider_startup_config(None),
            Some(&config),
            &state,
        )
        .expect_err("unusable target must fail");

        assert!(error.to_string().contains("config profile"));
        assert!(
            !state.exists(),
            "memory-only snapshot must not create state"
        );
    }
}

/// Proves memory-only discovery never waits on an externally contended config
/// inode because config is data, not lifecycle-lock authority.
#[cfg(unix)]
#[test]
fn memory_only_provider_snapshot_never_locks_external_config() {
    use fs2::FileExt as _;

    let temp = TempDir::new().expect("tempdir");
    let config = temp.path().join("config/providers/provider-work");
    std::fs::create_dir_all(&config).expect("config root");
    std::fs::write(config.join("portable.json"), b"{}").expect("profile");
    let external = File::open(&config).expect("config directory");
    external.lock_exclusive().expect("external lock");
    let config_root = temp.path().join("config");
    let state = temp.path().join("state");
    let startup = builtin_provider_startup_config(None);
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(provider_startup::snapshot_memory_only_provider_settings(
            &startup,
            Some(&config_root),
            &state,
        ))
        .expect("result");
    });

    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("config lock must not block discovery");
    fs2::FileExt::unlock(&external).expect("unlock");
    worker.join().expect("worker");
    assert!(result.is_ok());
}

/// Proves config/state path aliasing is a logical duplicate error and never a
/// second lock acquisition.
#[cfg(unix)]
#[test]
fn provider_startup_rejects_config_state_alias_without_deadlock() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let state_profiles = state.join("provider-state/provider-work");
    std::fs::create_dir_all(&state_profiles).expect("state profiles");
    std::fs::write(state_profiles.join("alias.json"), b"{}").expect("profile");
    let config = temp.path().join("config");
    std::fs::create_dir_all(config.join("providers")).expect("config providers");
    symlink(&state_profiles, config.join("providers/provider-work")).expect("logical alias");

    let error = provider_startup::snapshot_memory_only_provider_settings(
        &builtin_provider_startup_config(None),
        Some(&config),
        &state,
    )
    .expect_err("alias duplicate");

    assert!(error.to_string().contains("aliases provider config"));
}

/// Proves identical cross-layer bytes remain an ownership error rather than
/// being silently coalesced.
#[test]
fn provider_startup_rejects_cross_layer_duplicate_profiles() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let config = temp.path().join("config");
    for profiles in [
        state.join("provider-state/provider-work"),
        config.join("providers/provider-work"),
    ] {
        std::fs::create_dir_all(&profiles).expect("profile root");
        std::fs::write(profiles.join("duplicate.json"), b"{}").expect("profile");
    }

    let error = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(None),
        Some(&config),
        &state,
        &SecretSources::default(),
    )
    .expect_err("duplicate must fail");

    assert!(
        error
            .to_string()
            .contains("duplicated across config and state")
    );
}

/// Proves optional duplicate failures retain safe source identity in the
/// visible startup diagnostic.
#[test]
fn optional_provider_duplicate_diagnostic_is_source_aware() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let config = temp.path().join("config");
    for profiles in [
        state.join("provider-state/provider-work"),
        config.join("providers/provider-work"),
    ] {
        std::fs::create_dir_all(&profiles).expect("profile root");
        std::fs::write(profiles.join("duplicate.json"), b"{}").expect("profile");
    }
    let mut startup = builtin_provider_startup_config(None);
    startup
        .extensions
        .get_mut("provider-work")
        .expect("provider")
        .require = false;

    let snapshot =
        provider_startup::snapshot_memory_only_provider_settings(&startup, Some(&config), &state)
            .expect("optional snapshot");

    assert!(snapshot.skipped_extensions.contains("provider-work"));
    assert!(
        snapshot.diagnostics[0]
            .message
            .contains("duplicated across config and state")
    );
}

/// Proves the retired state location is wholly undiscovered.
#[test]
fn provider_startup_ignores_retired_provider_settings_tree() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let retired = state.join("provider-settings/provider-work");
    std::fs::create_dir_all(&retired).expect("retired root");
    std::fs::write(retired.join("legacy.json"), b"not even json").expect("retired profile");

    let snapshot = provider_startup::snapshot_memory_only_provider_settings(
        &builtin_provider_startup_config(None),
        None,
        &state,
    )
    .expect("snapshot");

    assert!(snapshot.settings["provider-work"].is_empty());
}

/// Proves the 4,096-file limit applies to the merged generation rather than
/// independently permitting a full limit in each source.
#[test]
fn provider_startup_applies_file_bound_across_merged_sources() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state/provider-state/provider-work");
    let config = temp.path().join("config/providers/provider-work");
    std::fs::create_dir_all(&state).expect("state root");
    std::fs::create_dir_all(&config).expect("config root");
    for index in 0..2_048 {
        std::fs::write(config.join(format!("c{index:04}.json")), b"{}").expect("config profile");
    }
    for index in 0..2_049 {
        std::fs::write(state.join(format!("s{index:04}.json")), b"{}").expect("state profile");
    }

    let error = provider_startup::snapshot_memory_only_provider_settings(
        &builtin_provider_startup_config(None),
        Some(&temp.path().join("config")),
        temp.path().join("state").as_path(),
    )
    .expect_err("merged file bound");

    assert!(error.to_string().contains("exceeds 4096 files"));
}

/// Proves aggregate bytes from config and state share one protocol-safe budget.
#[test]
fn provider_startup_applies_byte_bound_across_merged_sources() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state/provider-state/provider-work");
    let config = temp.path().join("config/providers/provider-work");
    std::fs::create_dir_all(&state).expect("state root");
    std::fs::create_dir_all(&config).expect("config root");
    let one_mib = vec![b' '; 1024 * 1024];
    for index in 0..8 {
        std::fs::write(config.join(format!("c{index}.json")), &one_mib).expect("config profile");
        std::fs::write(state.join(format!("s{index}.json")), &one_mib).expect("state profile");
    }

    let error = provider_startup::snapshot_memory_only_provider_settings(
        &builtin_provider_startup_config(None),
        Some(&temp.path().join("config")),
        temp.path().join("state").as_path(),
    )
    .expect_err("merged byte bound");

    assert!(
        error
            .to_string()
            .contains("merged provider snapshot exceeds")
    );
}

/// Proves a missing declaration overwrites an older named materialization with
/// an empty typed record and emits only a value-redacted disabling diagnostic.
#[test]
fn provider_startup_missing_declaration_suppresses_stale_credential() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    std::fs::write(settings.join("deepseek.json"), named_provider_settings()).expect("settings");
    let credential = state
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json");
    std::fs::create_dir_all(credential.parent().expect("parent")).expect("credential root");
    std::fs::write(
        &credential,
        br#"{"version":0,"kind":"api_key","value":"stale-secret"}"#,
    )
    .expect("stale credential");

    let ProviderStartupSnapshot {
        bound_names,
        diagnostics,
        ..
    } = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(None),
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("startup snapshot");

    let record: serde_json::Value =
        ciborium::from_reader(std::fs::read(&credential).expect("credential").as_slice())
            .expect("typed record");
    assert_eq!(record["value"], "");
    assert!(bound_names["provider-work"].contains("provider_key"));
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains("deepseek"));
    assert!(!diagnostics[0].message.contains("stale-secret"));
    let mut harness = quiet_provider_harness(state.join("notice-state")).expect("harness");
    harness.emit_extension_startup_diagnostics(&diagnostics);
    assert!(event_log_contains_source_event(
        &harness,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::HarnessNotice(notice)
                if notice.purpose == tau_proto::NoticePurpose::Alert
                    && notice.level == tau_proto::NoticeLevel::Warning
                    && notice.message.contains("deepseek")
                    && !notice.message.contains("stale-secret")
        )
    ));
}

/// Proves direct-entry API-key records remain unchanged across repeated
/// startup snapshots, which protects detached dev-tmux scratch credentials.
#[test]
fn provider_startup_direct_entry_preserves_credential_across_restarts() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    std::fs::write(
        settings.join("deepseek.json"),
        br#"{"kind":"chat_completions","credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef"}}"#,
    )
    .expect("settings");
    let credential = state
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json");
    std::fs::create_dir_all(credential.parent().expect("parent")).expect("credential root");
    let original = br#"{"version":0,"kind":"api_key","value":"scratch-snapshot"}"#;
    std::fs::write(&credential, original).expect("credential");

    for _ in 0..2 {
        let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
            &builtin_provider_startup_config(None),
            None,
            &state,
            &SecretSources::default(),
        )
        .expect("startup snapshot");
        assert!(!snapshot.bound_names.contains_key("provider-work"));
        assert!(snapshot.diagnostics.is_empty());
        assert_eq!(
            std::fs::read(&credential).expect("credential after startup"),
            original
        );
    }
}

/// Proves provider snapshot failures follow the extension's required/optional
/// startup policy instead of unconditionally aborting the harness.
#[cfg(unix)]
#[test]
fn provider_startup_settings_failure_skips_optional_but_rejects_required() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&state).expect("state");
    symlink(temp.path(), state.join("provider-state")).expect("settings symlink");
    let mut optional = builtin_provider_startup_config(None);
    optional
        .extensions
        .get_mut("provider-work")
        .expect("provider")
        .require = false;

    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &optional,
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("optional provider failure");
    assert!(snapshot.skipped_extensions.contains("provider-work"));
    assert_eq!(snapshot.diagnostics.len(), 1);
    assert!(
        provider_startup::snapshot_and_materialize_named_provider_credentials(
            &builtin_provider_startup_config(None),
            None,
            &state,
            &SecretSources::default(),
        )
        .is_err()
    );
}

/// Proves malformed source data never destructively replaces the previous
/// credential; optional providers skip while required providers fail startup.
#[test]
fn provider_startup_source_error_preserves_stale_credential() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    std::fs::write(settings.join("deepseek.json"), named_provider_settings()).expect("settings");
    std::fs::create_dir_all(state.join("secrets")).expect("source root");
    std::fs::write(state.join("secrets/provider_key.yaml"), [0xff]).expect("invalid source");
    let credential = state
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json");
    std::fs::create_dir_all(credential.parent().expect("credential parent"))
        .expect("credential root");
    let stale = br#"{"version":0,"kind":"api_key","value":"stale"}"#;
    std::fs::write(&credential, stale).expect("stale credential");
    let mut optional =
        builtin_provider_startup_config(Some(tau_config::settings::ExtensionSecretEntry {
            optional: false,
        }));
    optional
        .extensions
        .get_mut("provider-work")
        .expect("provider")
        .require = false;

    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &optional,
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("optional provider failure");
    assert!(snapshot.skipped_extensions.contains("provider-work"));
    assert_eq!(std::fs::read(&credential).expect("credential"), stale);
    let error = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(Some(tau_config::settings::ExtensionSecretEntry {
            optional: false,
        })),
        None,
        &state,
        &SecretSources::default(),
    )
    .expect_err("required source error")
    .to_string();
    assert!(!error.contains(state.to_string_lossy().as_ref()));
    assert!(!error.contains("provider_key.yaml"));
    assert_eq!(std::fs::read(credential).expect("credential"), stale);
}

/// Proves direct stored credentials remain outside rematerialization authority
/// while an explicit keyless marker creates and changes no Secret state.
#[test]
fn provider_startup_preserves_direct_and_explicit_keyless_secret_state() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    std::fs::write(
        settings.join("direct.json"),
        serde_json::to_vec(&serde_json::json!({
            "kind": "chat_completions",
            "credential": {
                "kind": "api_key",
                "identity": "fedcba9876543210fedcba9876543210"
            }
        }))
        .expect("direct settings"),
    )
    .expect("direct settings file");
    std::fs::write(
        settings.join("keyless.json"),
        serde_json::to_vec(&serde_json::json!({
            "kind": "chat_completions",
            "credential": {"kind": "none"}
        }))
        .expect("keyless settings"),
    )
    .expect("keyless settings file");
    let direct_credential = state
        .join("secrets/ext/provider-work/providers/fedcba9876543210fedcba9876543210/api-key.json");
    std::fs::create_dir_all(direct_credential.parent().expect("parent")).expect("credential root");
    let direct_record = serde_json::to_vec(&serde_json::json!({
        "version": 0, "kind": "api_key", "value": "direct-key"
    }))
    .expect("direct record");
    std::fs::write(&direct_credential, &direct_record).expect("direct credential");
    let keyless_credential = state.join("secrets/ext/provider-work/providers/keyless/api-key.json");

    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(None),
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("startup snapshot");

    assert!(snapshot.settings["provider-work"].contains_key("keyless.json"));
    assert_eq!(
        std::fs::read(direct_credential).expect("direct credential"),
        direct_record
    );
    assert!(!keyless_credential.exists());
}

const SHARED_API_KEY_IDENTITY: &str = "0123456789abcdef0123456789abcdef";
const OTHER_API_KEY_IDENTITY: &str = "fedcba9876543210fedcba9876543210";

fn write_api_key_profile(path: &Path, identity: &str, source_name: Option<&str>) {
    let mut credential = serde_json::json!({"kind": "api_key", "identity": identity});
    if let Some(name) = source_name {
        credential["source"] = serde_json::json!({"kind": "named_secret", "name": name});
    }
    std::fs::create_dir_all(path.parent().expect("profile parent")).expect("profiles root");
    std::fs::write(
        path,
        serde_json::json!({
            "kind": "chat_completions",
            "base_url": "https://example.invalid",
            "credential": credential,
        })
        .to_string(),
    )
    .expect("profile");
}

/// A binding conflict in the merged config/state generation never reaches the
/// built-in provider or publishes even unrelated named records for that
/// instance.
#[test]
fn provider_startup_rejects_conflicting_api_key_bindings_before_publication() {
    use tau_config::settings::{ExtensionSecretEntry, TauDirs};

    for (require, first, second, other_value) in [
        // Missing/present in either filename order; equal bytes do not make
        // different names interchangeable.
        (true, Some("provider_key"), Some("other_key"), None),
        (true, Some("other_key"), Some("provider_key"), None),
        (
            true,
            Some("provider_key"),
            Some("other_key"),
            Some("key-canary"),
        ),
        // Named/direct must not clobber the existing direct record.
        (false, Some("provider_key"), None, None),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let state = temp.path().join("state");
        let config_root = temp.path().join("config");
        let config_profiles = config_root.join("providers/provider-work");
        let state_profiles = state.join("provider-state/provider-work");
        write_api_key_profile(
            &config_profiles.join("b.json"),
            SHARED_API_KEY_IDENTITY,
            first,
        );
        write_api_key_profile(
            &state_profiles.join("c.json"),
            SHARED_API_KEY_IDENTITY,
            second,
        );
        write_api_key_profile(
            &state_profiles.join("a.json"),
            OTHER_API_KEY_IDENTITY,
            Some("provider_key"),
        );
        let credentials = state.join("secrets/ext/provider-work/providers");
        let shared_record = credentials
            .join(SHARED_API_KEY_IDENTITY)
            .join("api-key.json");
        std::fs::create_dir_all(shared_record.parent().expect("shared parent"))
            .expect("credential root");
        let original = br#"{"version":0,"kind":"api_key","value":"original-canary"}"#;
        std::fs::write(&shared_record, original).expect("existing shared record");
        std::fs::write(state.join("secrets/provider_key.yaml"), "key-canary")
            .expect("present source");
        if let Some(value) = other_value {
            std::fs::write(state.join("secrets/other_key.yaml"), value).expect("other source");
        }
        let declaration = ExtensionSecretEntry { optional: false };
        let mut config = builtin_provider_startup_config(Some(declaration.clone()));
        let extension = config
            .extensions
            .get_mut("provider-work")
            .expect("provider");
        extension.require = require;
        extension
            .secrets
            .insert("other_key".to_owned(), declaration);
        extension.command = temp.path().join("must-not-spawn").display().to_string();

        let result = Harness::start_with_admission(
            &config,
            state.clone(),
            TauDirs {
                config_dir: Some(config_root),
                state_dir: Some(temp.path().join("runtime")),
            },
            "provider-binding-conflict",
            HarnessSessionLaunch {
                mode: HarnessSessionLaunchMode::New,
                storage_mode: crate::HarnessStorageMode::Durable,
            },
            HarnessStartupInputs {
                admission: (),
                exit_on_disconnect: false,
                initial_client: None,
                internal_tool_handlers: Vec::new(),
                environment: None,
                extra_agents_dirs: Vec::new(),
                memory_only_agent_store: false,
                project_root: temp.path().canonicalize().expect("project root"),
                extension_stderr_mirror: None,
                before_session_init: None,
            },
            &mut None,
        );
        let assert_conflict = |message: &str| {
            assert!(message.contains("provider-work") && message.contains("conflicting source"));
            for redacted in [
                "provider_key",
                "other_key",
                "key-canary",
                SHARED_API_KEY_IDENTITY,
            ] {
                assert!(!message.contains(redacted), "{message}");
            }
        };
        if require {
            match result {
                Err(HarnessError::Participant(message)) => assert_conflict(&message),
                Err(error) => panic!("unexpected startup error: {error}"),
                Ok(_) => panic!("required provider conflict must fail startup"),
            }
        } else {
            let (mut harness, _, _) =
                result.expect("optional provider conflict must not fail startup");
            assert!(harness.extensions.entries.is_empty());
            assert!(harness.config.provider_settings_snapshots.is_empty());
            assert!(event_log_contains_source_event(
                &harness,
                HARNESS_CONNECTION_ID,
                |event| match event {
                    Event::HarnessNotice(notice)
                        if notice.level == tau_proto::NoticeLevel::Warning
                            && notice.message.contains("conflicting source") =>
                    {
                        assert_conflict(&notice.message);
                        true
                    }
                    _ => false,
                }
            ));
            assert!(!event_log_contains_source_event(
                &harness,
                HARNESS_CONNECTION_ID,
                |event| matches!(
                    event,
                    Event::HarnessNotice(notice)
                        if notice.message.contains("its configured secrets could not be resolved")
                )
            ));
            harness.shutdown().expect("shutdown");
        }
        assert_eq!(
            std::fs::read(shared_record).expect("shared record"),
            original
        );
        assert!(!credentials.join(OTHER_API_KEY_IDENTITY).exists());
    }
}

/// Sharing the same binding is allowed, and a different slot may use a
/// different binding.
#[test]
fn provider_startup_allows_matching_api_key_bindings_and_distinct_slots() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let profiles = state.join("provider-state/provider-work");
    for name in ["named-a.json", "named-b.json"] {
        write_api_key_profile(
            &profiles.join(name),
            SHARED_API_KEY_IDENTITY,
            Some("provider_key"),
        );
    }
    for name in ["direct-a.json", "direct-b.json"] {
        write_api_key_profile(&profiles.join(name), OTHER_API_KEY_IDENTITY, None);
    }
    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &builtin_provider_startup_config(None),
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("compatible profiles");
    assert_eq!(snapshot.settings["provider-work"].len(), 4);
    assert!(snapshot.skipped_extensions.is_empty());
    let credentials = state.join("secrets/ext/provider-work/providers");
    assert!(
        credentials
            .join(SHARED_API_KEY_IDENTITY)
            .join("api-key.json")
            .exists()
    );
    assert!(!credentials.join(OTHER_API_KEY_IDENTITY).exists());
}

/// Proves all configured Provider instances retain bounded settings snapshots,
/// while named credential materialization remains restricted to the exact
/// built-in provider component.
#[test]
fn custom_provider_retains_settings_without_builtin_materialization() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let settings =
        tau_config::settings::extension_provider_settings_dir_of(&state, "provider-work")
            .expect("settings");
    std::fs::create_dir_all(&settings).expect("settings root");
    std::fs::write(settings.join("custom.json"), br#"{"custom":true}"#).expect("settings");
    let mut config = builtin_provider_startup_config(None);
    config
        .extensions
        .get_mut("provider-work")
        .expect("provider")
        .args = vec!["custom-provider".to_owned()];

    let ProviderStartupSnapshot {
        settings: snapshots,
        bound_names,
        diagnostics,
        ..
    } = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &config,
        None,
        &state,
        &SecretSources::default(),
    )
    .expect("startup snapshot");

    assert_eq!(
        snapshots["provider-work"]["custom.json"],
        br#"{"custom":true}"#
    );
    assert!(bound_names.is_empty());
    assert!(diagnostics.is_empty());
    assert!(!state.join("secrets/ext/provider-work").exists());
}

/// Concrete provider model metadata, rather than a manually assembled template
/// context, controls parallel-tool guidance in normal and preview rendering.
#[test]
fn provider_model_parallel_capability_flows_into_prompt_rendering() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let model: tau_proto::ModelId = "test/model".parse().expect("model id");
    let mut info = staged_provider_model("test/model");
    info.supported_tool_types.clear();
    info.supports_parallel_tool_calls = true;
    h.provider_runtime.model_info.insert(model.clone(), info);
    h.config.selected_model = Some(model);

    let normal = h.build_system_prompt_for_role(&h.config.selected_role);
    let preview_agent_id = crate::parse_agent_id("preview-context");
    let preview = h
        .build_system_prompt_for_role_preview(&h.config.selected_role, &preview_agent_id)
        .expect("preview prompt");

    assert!(normal.contains("at most one tool call"));
    assert!(preview.contains("at most one tool call"));
    assert!(!normal.contains("multiple independent tool calls"));
    assert!(!preview.contains("multiple independent tool calls"));
    h.shutdown().expect("shutdown");
}

#[test]
fn duplicate_provider_is_rejected_without_ambiguous_fallback() {
    // A different connection cannot become a hidden fallback owner selected by
    // registration arrival order.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let spec = shell_tool_spec(&h);
    let report = h
        .tool_routing
        .registry
        .register(&crate::test_connection_id("conn-duplicate-shell"), spec);
    assert!(!report.errors.is_empty());

    unregister_shell(&mut h);
    assert!(h.tool_routing.registry.providers_for("shell").is_empty());

    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(
        &cid,
        PendingPrompt::user("after partial unregister".to_owned()),
    )
    .expect("dispatch user prompt");

    let prompt = read_nth_prompt_created(&h, 0);
    assert!(!prompt_context_contains(&prompt, "<tool_availability"));
    assert!(!prompt_has_tool(&prompt, "shell"));

    h.shutdown().expect("shutdown");
}

#[test]
fn provider_startup_prepares_private_secret_tree_before_spawn()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    for seeded in [false, true] {
        let temp = TempDir::new()?;
        let config = temp.path().join("config");
        let state = temp.path().join("state");
        std::fs::create_dir(&state)?;
        let profiles = config.join("providers/provider-work");
        std::fs::create_dir_all(&profiles)?;
        std::fs::write(profiles.join("deepseek.json"), named_provider_settings())?;
        let directories = ["secrets", "secrets/ext", "secrets/ext/provider-work"];
        if seeded {
            std::fs::create_dir_all(state.join("secrets/ext"))?;
            for name in &directories[..2] {
                std::fs::set_permissions(
                    state.join(name),
                    path_std_fs::Permissions::from_mode(0o755),
                )?;
            }
        }
        provider_startup::snapshot_and_materialize_named_provider_credentials(
            &builtin_provider_startup_config(None),
            Some(&config),
            &state,
            &SecretSources::default(),
        )?;
        for name in directories {
            let metadata = std::fs::metadata(state.join(name))?;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700, "{name}");
        }
    }
    Ok(())
}

/// An aliased legacy root belongs to config, even with different spellings.
#[test]
fn provider_startup_shared_roots_preserve_portable_profiles_and_modes() {
    use std::fs::Permissions;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path();
    let config = state.join("config-link");
    symlink(state, &config).expect("config alias");
    let profiles = state.join("providers/provider-work");
    let startup = builtin_provider_startup_config(None);
    let start = |config| {
        provider_startup::snapshot_and_materialize_named_provider_credentials(
            &startup,
            Some(config),
            state,
            &SecretSources::default(),
        )
        .expect("persistent startup")
    };
    start(state);
    assert!(!state.join("providers").exists());
    assert!(state.join("provider-state/provider-work").is_dir());
    std::fs::create_dir_all(&profiles).expect("config");
    std::fs::write(profiles.join("portable.json"), b"{}").expect("profile");
    let dirs = [profiles.parent().expect("parent"), profiles.as_path()];
    for dir in dirs {
        std::fs::set_permissions(dir, Permissions::from_mode(0o755)).expect("profile fixture");
    }
    for root in [state, config.as_path()] {
        let snapshot = start(root);
        assert_eq!(snapshot.settings["provider-work"]["portable.json"], b"{}");
        assert!(snapshot.diagnostics.is_empty());
    }
    for dir in dirs {
        assert_eq!(
            std::fs::metadata(dir).expect("mode").permissions().mode() & 0o777,
            0o755
        );
    }
}

/// Legacy discovery warns without migrating or creating preview state.
#[test]
fn provider_startup_legacy_state_fallback_and_conflict() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path();
    let legacy = state.join("providers/provider-work");
    let current = state.join("provider-state/provider-work");
    std::fs::create_dir_all(&legacy).expect("profile fixture");
    std::fs::write(legacy.join("local.json"), b"{}").expect("profile fixture");
    let startup = builtin_provider_startup_config(None);
    let preview =
        || provider_startup::snapshot_memory_only_provider_settings(&startup, None, state);
    let snapshot = preview().expect("preview");
    assert_eq!(snapshot.settings["provider-work"]["local.json"], b"{}");
    assert!(
        snapshot.diagnostics[0]
            .message
            .contains("provider-state/provider-work")
    );
    assert!(!current.exists());
    std::fs::create_dir_all(&current).expect("profile fixture");
    let snapshot = provider_startup::snapshot_and_materialize_named_provider_credentials(
        &startup,
        None,
        state,
        &SecretSources::default(),
    )
    .expect("legacy startup");
    assert!(snapshot.diagnostics[0].message.contains("move"));
    std::fs::write(current.join("other.json"), b"{}").expect("profile fixture");
    assert!(
        preview()
            .expect_err("invalid state")
            .to_string()
            .contains("both providers")
    );

    let mut optional = builtin_provider_startup_config(None);
    optional
        .extensions
        .get_mut("provider-work")
        .expect("instance")
        .require = false;
    let skipped = provider_startup::snapshot_memory_only_provider_settings(&optional, None, state)
        .expect("skip conflict");
    assert!(skipped.diagnostics[0].message.contains("consolidate"));
    std::fs::remove_file(legacy.join("local.json")).expect("profile fixture");
    assert!(preview().expect("empty legacy").diagnostics.is_empty());
    std::fs::remove_file(current.join("other.json")).expect("profile fixture");
    std::fs::write(legacy.join("bad"), b"").expect("profile fixture");
    assert!(
        preview()
            .expect_err("invalid state")
            .to_string()
            .contains("not a valid")
    );
}

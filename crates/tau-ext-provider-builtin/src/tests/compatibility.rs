use std::{io as path_std_io, net as path_std_net};

use super::*;

const COMPAT_FIXTURE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/compat");

fn read_compat_fixture(relative: &str) -> String {
    std::fs::read_to_string(format!("{COMPAT_FIXTURE_ROOT}/{relative}"))
        .unwrap_or_else(|error| panic!("read compatibility fixture {relative}: {error}"))
}

fn load_profile_fixture(relative: &str) -> BuiltinProviderProfile {
    serde_json::from_str(&read_compat_fixture(relative))
        .unwrap_or_else(|error| panic!("decode compatibility profile {relative}: {error}"))
}

fn assert_canonical_profile_fixture(relative: &str) -> BuiltinProviderProfile {
    let source = read_compat_fixture(relative);
    let profile: BuiltinProviderProfile = serde_json::from_str(&source)
        .unwrap_or_else(|error| panic!("decode compatibility profile {relative}: {error}"));
    let encoded = format!(
        "{}\n",
        serde_json::to_string_pretty(&profile).expect("serialize compatibility profile")
    );
    assert_eq!(encoded, source, "canonical profile changed: {relative}");
    profile
}

/// Current persisted profile fixtures for every supported provider kind must
/// decode and canonically reserialize byte-for-byte.
#[test]
fn profile_fixtures_round_trip_canonically() {
    for fixture in [
        "profiles/chatgpt.json",
        "profiles/chat_completions.json",
        "profiles/openrouter.json",
    ] {
        assert_canonical_profile_fixture(fixture);
    }
}

/// The pre-446c boolean cache-key fixture must fail closed, proving the
/// approved schema break cannot silently send GPT-5.6 implicit cache writes.
#[test]
fn legacy_prompt_cache_key_fixture_is_rejected() {
    let source = read_compat_fixture("profiles/chat_completions_legacy_prompt_cache_key.json");
    assert!(serde_json::from_str::<BuiltinProviderProfile>(&source).is_err());
}

/// The generic Responses profile must serialize its explicit API-key route
/// without acquiring a vendor preset, discovery state, or chaining setting.
#[test]
fn responses_profile_round_trips_canonically() {
    let profile = assert_canonical_profile_fixture("profiles/responses.json");
    let BuiltinProviderProfile::Responses(provider) = profile else {
        panic!("Responses fixture selected the wrong profile kind");
    };
    assert_eq!(provider.base_url, "https://example.test/v1");
    assert_eq!(provider.models.len(), 1);
}

fn compatibility_profiles() -> BuiltinProviderProfiles {
    let chatgpt = ProviderName::new("chatgpt");
    BuiltinProviderProfiles {
        credentials: BTreeMap::from([(
            chatgpt.clone(),
            ProviderCredential::Stored(
                ProviderCredentialReference::new(
                    ProviderCredentialIdentity::parse("0123456789abcdef0123456789abcdef")
                        .expect("valid credential identity"),
                    ProviderCredentialSlot::OAuth,
                    None,
                )
                .expect("valid OAuth credential reference"),
            ),
        )]),
        missing_logins: Default::default(),
        providers: BTreeMap::from([
            (chatgpt, load_profile_fixture("profiles/chatgpt.json")),
            (
                ProviderName::new("local"),
                load_profile_fixture("profiles/chat_completions.json"),
            ),
            (
                ProviderName::new("router"),
                load_profile_fixture("profiles/openrouter.json"),
            ),
        ]),
    }
}

/// The serialized public profile must resolve to the distinct generic
/// HTTP/SSE backend rather than either Chat Completions or private Codex.
#[test]
fn responses_profile_routes_to_public_responses_backend() {
    let mut profiles = compatibility_profiles();
    profiles.providers.insert(
        ProviderName::new("responses"),
        load_profile_fixture("profiles/responses.json"),
    );
    let mut rejections = OAuthRefreshRejectionCache::default();
    let model = ModelId::new(
        ProviderName::new("responses"),
        ModelName::new("fixture-model"),
    );
    let backend = resolve_prompt_backend_without_refresh(&model, &mut profiles, &mut rejections);
    let Some(PromptBackend::PublicResponses {
        provider,
        model_index,
    }) = backend
    else {
        panic!("Responses fixture must resolve to the public Responses backend");
    };
    assert_eq!(provider.base_url, "https://example.test/v1");
    assert_eq!(provider.models[model_index].id.as_str(), "fixture-model");
}

fn compatibility_route_snapshot(
    model: ModelId,
    profiles: &mut BuiltinProviderProfiles,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
) -> serde_json::Value {
    let requested = model.to_string();
    match resolve_prompt_backend_without_refresh(&model, profiles, refresh_rejections) {
        Some(PromptBackend::Responses(config)) => serde_json::json!({
            "requested": requested,
            "backend": "responses",
            "model": config.model_id(),
            "mode": match config.mode() {
                CodexMode::Standard => "standard",
                CodexMode::LiteCompatibility => "lite_compatibility",
            },
            "base_url": config.base_url(),
            "surface": "chatgpt",
            "credential_present": config.has_credential(),
            "raw_context_window": config.raw_context_window(),
            "account_id_present": config.has_account_id(),
            "supports_reasoning_effort": config.supports_reasoning_effort(),
            "supports_reasoning_summary": config.supports_reasoning_summary(),
            "supports_verbosity": config.supports_verbosity(),
            "supports_encrypted_reasoning": config.supports_encrypted_reasoning(),
            "supports_websocket": true,
            "supports_compaction": config.supports_compaction(),
            "supports_prompt_cache_key": config.supports_prompt_cache_key(),
        }),
        Some(PromptBackend::ChatCompletions {
            provider,
            model_index,
        }) => serde_json::json!({
            "requested": requested,
            "backend": "chat_completions",
            "provider": {
                "base_url": provider.base_url,
                "credential_present": !provider.api_key.trim().is_empty(),
                "max_output_tokens": provider.max_output_tokens,
                "extra_body": provider.extra_body,
                "compat": provider.compat,
            },
            "model": provider.models[model_index],
        }),
        Some(PromptBackend::PublicResponses {
            provider,
            model_index,
        }) => serde_json::json!({
            "requested": requested,
            "backend": "responses",
            "provider": {
                "base_url": provider.base_url,
                "credential_present": !provider.api_key.trim().is_empty(),
                "max_output_tokens": provider.max_output_tokens,
            },
            "model": provider.models[model_index],
        }),
        Some(PromptBackend::ForwardedChatgpt(_)) => panic!("unexpected forwarded profile"),
        Some(PromptBackend::Grok { .. }) => {
            panic!("Grok is outside the generic compatibility fixture")
        }
        Some(PromptBackend::ChatGptPlan { .. }) => {
            panic!("ChatGPT plan is outside generic compatibility fixture")
        }
        Some(PromptBackend::Unavailable { .. }) => serde_json::json!({
            "requested": requested,
            "backend": "unavailable",
        }),
        None => serde_json::json!({
            "requested": requested,
            "backend": null,
        }),
    }
}

fn responses_event_snapshot() -> Vec<Event> {
    let mut prompt = minimal_prompt();
    prompt.agent_prompt_id = "compat-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    prompt.agent_id = tau_proto::AgentId::parse("compat-agent").expect("agent id");
    prompt.session_id = "compat-session"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");
    let request = CodexPrompt {
        system_prompt: "",
        context: &prompt.context,
        tools: &prompt.tools,
        hosted_tools: &prompt.hosted_tools,
        params: prompt.model_params,
        tool_choice: prompt.tool_choice,
        compaction: prompt.compaction,
        originator: &prompt.originator,
        session_id: &prompt.session_id,
        agent_id: &prompt.agent_id,
        debug_provider_requests: false,
    };
    let mut state = tau_provider_codex::test_stream_state();
    tau_provider_codex::test_append_message_delta(&mut state, 0, "compatibility text");
    let state = state.with_terminal_facts(10, 4, 2, "resp-compat".to_owned());
    let backend = ProviderBackend {
        kind: ProviderBackendKind::Responses,
        base_url: tau_provider_codex::DEFAULT_BASE_URL.to_owned(),
        transport: ProviderBackendTransport::Websocket,
        stale_chain_fallback: true,
    };
    let mut bytes = Vec::new();
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        let parsed_prompt_id = tau_proto::AgentPromptId::parse(prompt.agent_prompt_id.as_str())
            .expect("test prompt id");
        let target = ResponseUpdateTarget {
            agent_prompt_id: &parsed_prompt_id,
            agent_id: &prompt.agent_id,
            originator: &prompt.originator,
        };
        let emitted = emit_chatgpt_stream_update(
            &target,
            &state,
            &mut CodexStreamDeltaEmitter::default(),
            ProviderResponseStats {
                previous: tau_proto::ProviderResponseStatsSample::default(),
                current: tau_proto::ProviderResponseStatsSample {
                    response_bytes_received: 42,
                    elapsed_micros: 1_500,
                },
                first_semantic_output_elapsed_micros: None,
            },
            None,
            &mut writer,
        );
        assert!(emitted, "compatibility update must cross the output seam");
        finish_stream(
            &prompt.session_id,
            &tau_proto::AgentPromptId::parse(prompt.agent_prompt_id.as_str())
                .expect("test prompt id"),
            &prompt,
            &request,
            &backend,
            state,
            tau_provider_codex::test_debug_capture(),
            Some(tau_proto::WsPoolDelta {
                upgrades: 1,
                silent_reconnects: 0,
            }),
            false,
            tau_proto::ProviderAttempt::ONE,
            &mut writer,
        )
        .expect("finish compatibility response");
    }
    decode_frames(&bytes)
        .into_iter()
        .filter_map(|message| match message {
            tau_proto::HarnessInputMessage::Emit(emit) => Some(*emit.event),
            _ => None,
        })
        .collect()
}

fn chat_completions_event_snapshot(
    mut provider: ChatCompletionsProvider,
    model: ChatCompletionsModel,
    provider_name: &str,
) -> Vec<Event> {
    const BODY: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"compatibility text\"},",
        "\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,",
        "\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
        "data: [DONE]\n\n"
    );
    let listener =
        path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind compatibility server");
    let address = listener.local_addr().expect("compatibility server address");
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept compatibility request");
        let mut request = [0_u8; 8192];
        let _ =
            path_std_io::Read::read(&mut socket, &mut request).expect("read compatibility request");
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{BODY}",
            BODY.len()
        );
        path_std_io::Write::write_all(&mut socket, response.as_bytes())
            .expect("write compatibility response");
    });
    provider.base_url = format!("http://{address}");
    let mut prompt = minimal_prompt();
    prompt.agent_prompt_id = format!("{provider_name}-compat-prompt")
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    prompt.agent_id = tau_proto::AgentId::parse("compat-agent").expect("agent id");
    prompt.session_id = "compat-session"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");
    prompt.model = ModelId::new(ProviderName::new(provider_name), model.id.clone());
    let model_index = provider
        .models
        .iter()
        .position(|configured| configured.id == model.id)
        .expect("compatibility model belongs to route");
    let backend = PromptBackend::ChatCompletions {
        provider: Arc::new(provider),
        model_index,
    };
    let mut bytes = Vec::new();
    let runtime = CodexRuntime::new(Arc::new(test_network_policy()));
    let mut abort = RecordingRetrySleeper;
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        let retry = handle_prompt_backend(
            &prompt.agent_prompt_id,
            &backend,
            &prompt,
            &mut writer,
            &mut abort,
            ChatGptPromptExecutionContext {
                image_resolution: None,
                debug_provider_requests: false,
                runtime: &runtime,
                prior_backend: None,
                logical_attempt: tau_provider_codex::LogicalAttempt::new(1),
                compact_route_unavailable: &|_| {},
            },
            &mut |_| {},
        )
        .expect("run compatibility Chat Completions prompt");
        assert!(retry.is_none(), "compatibility success must be terminal");
    }
    server.join().expect("join compatibility server");
    let mut events = Vec::new();
    let mut text = String::new();
    let mut first_semantic = None;
    let mut previous = tau_proto::ProviderResponseStatsSample::default();
    for message in decode_frames(&bytes) {
        let tau_proto::HarnessInputMessage::Emit(emit) = message else {
            continue;
        };
        match *emit.event {
            Event::ProviderResponseUpdatedReported(update) => {
                assert!(events.is_empty(), "progress must precede terminal events");
                assert_eq!(update.agent_prompt_id, prompt.agent_prompt_id);
                assert_eq!(update.agent_id, prompt.agent_id);
                assert_eq!(update.originator, prompt.originator);
                assert!(update.compaction.is_none());
                assert!(update.status.is_none());

                let stats = update
                    .response_stats
                    .expect("Chat Completions response stats");
                assert_eq!(stats.previous, previous);
                assert!(stats.current.response_bytes_received >= previous.response_bytes_received);
                assert!(stats.current.elapsed_micros >= previous.elapsed_micros);
                if first_semantic.is_some() {
                    assert_eq!(stats.first_semantic_output_elapsed_micros, first_semantic);
                }
                if let Some(elapsed) = stats.first_semantic_output_elapsed_micros {
                    assert!(elapsed <= stats.current.elapsed_micros);
                    assert!(elapsed >= previous.elapsed_micros || first_semantic.is_some());
                    first_semantic = Some(elapsed);
                }
                previous = stats.current;

                for delta in update.deltas {
                    assert!(first_semantic.is_some(), "text must carry semantic timing");
                    let tau_proto::ProviderResponseTextDelta::Message {
                        output_index: 0,
                        text: part,
                        phase: None,
                    } = delta
                    else {
                        panic!("unexpected compatibility delta: {delta:?}");
                    };
                    text.push_str(&part);
                }
            }
            Event::ProviderResponseFinishedReported(mut finished) => {
                if let Some(backend) = finished.backend.as_mut() {
                    backend.base_url = "<loopback-fixture>".to_owned();
                }
                events.push(Event::ProviderResponseFinishedReported(finished));
            }
            other => events.push(other),
        }
    }

    // TCP can split or coalesce reads, and [DONE] can be parsed without
    // reading the last blank newline. Snapshot one canonical progress report
    // after validating the real sample chain; keep terminal events unchanged.
    let body_bytes = BODY.len() as u64;
    assert!((body_bytes - 1..=body_bytes).contains(&previous.response_bytes_received));
    assert!(first_semantic.is_some(), "semantic timing was not reported");
    events.insert(
        0,
        Event::ProviderResponseUpdatedReported(tau_proto::ProviderResponseUpdated {
            agent_prompt_id: prompt.agent_prompt_id,
            agent_id: prompt.agent_id,
            originator: prompt.originator,
            deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                output_index: 0,
                text,
                phase: None,
            }],
            compaction: None,
            status: None,
            response_stats: Some(ProviderResponseStats {
                previous: tau_proto::ProviderResponseStatsSample::default(),
                current: tau_proto::ProviderResponseStatsSample {
                    response_bytes_received: body_bytes,
                    elapsed_micros: 0,
                },
                first_semantic_output_elapsed_micros: Some(0),
            }),
        }),
    );
    events
}

fn compatibility_event_snapshot() -> serde_json::Value {
    let profiles = compatibility_profiles();
    let BuiltinProviderProfile::ChatCompletions(local) = profiles.providers["local"].clone() else {
        panic!("local compatibility profile kind")
    };
    let local_model = local.models[0].clone();
    let BuiltinProviderProfile::OpenRouter(router) = profiles.providers["router"].clone() else {
        panic!("router compatibility profile kind")
    };
    let router_provider = router.to_chat_completions();
    let router_model = router_provider.models[0].clone();
    serde_json::json!({
        "responses": responses_event_snapshot(),
        "chat_completions": chat_completions_event_snapshot(local, local_model, "local"),
        "openrouter": chat_completions_event_snapshot(
            router_provider,
            router_model,
            "router",
        ),
    })
}

/// Model publication, exact configured-model routing, and public provider event
/// serialization form one compatibility snapshot for later ownership cutovers.
#[test]
fn model_routing_and_event_compatibility_snapshot() {
    let mut profiles = compatibility_profiles();
    // The frozen snapshot exercises Lite routing, now selected by the harness.
    profiles.apply_codemode(&Codemode::ExecOnly.into());
    let models = models_for_profiles(&profiles);
    let mut refresh_rejections = OAuthRefreshRejectionCache::default();
    let routes = [
        ModelId::new(ProviderName::new("chatgpt"), ModelName::new("gpt-5.6-sol")),
        ModelId::new(
            ProviderName::new("chatgpt"),
            ModelName::new("gpt-6.3-astra"),
        ),
        ModelId::new(ProviderName::new("local"), ModelName::new("local-model")),
        ModelId::new(ProviderName::new("router"), ModelName::new("vendor/model")),
        ModelId::new(ProviderName::new("local"), ModelName::new("missing")),
    ]
    .into_iter()
    .map(|model| compatibility_route_snapshot(model, &mut profiles, &mut refresh_rejections))
    .collect::<Vec<_>>();
    let actual = serde_json::json!({
        "models": models,
        "routes": routes,
        "events": compatibility_event_snapshot(),
    });
    let expected: serde_json::Value =
        serde_json::from_str(&read_compat_fixture("snapshots/models-routing-events.json"))
            .expect("decode compatibility snapshot");
    assert_eq!(
        actual,
        expected,
        "provider compatibility snapshot changed:\n{}",
        serde_json::to_string_pretty(&actual).expect("render actual snapshot")
    );
}

/// Historical canonical responses fail the deliberate final-status schema
/// break. Their provider observation payloads still preserve transport
/// defaults; neither that report decoding nor older envelope decoding supplies
/// missing authority.
#[test]
fn legacy_provider_session_fixtures_are_rejected() {
    let load = |stem: &str| {
        let mut value: serde_json::Value =
            serde_json::from_str(&read_compat_fixture(&format!("sessions/{stem}.json")))
                .expect("decode historical fixture JSON");
        let error = serde_json::from_value::<Event>(value.clone())
            .expect_err("reject old canonical response");
        assert!(error.to_string().contains("final_status_disposition"));
        value["event"] = serde_json::json!("provider.response_finished_reported");
        let expected: Event = serde_json::from_value(value).expect("decode observation payload");
        let temporary = tempfile::tempdir().expect("temporary agent store");
        let agent_dir = temporary.path().join("legacy-agent");
        std::fs::create_dir(&agent_dir).expect("create fixture agent directory");
        std::fs::copy(
            format!("{COMPAT_FIXTURE_ROOT}/sessions/{stem}.events.cbor"),
            agent_dir.join("events.cbor"),
        )
        .expect("copy durable compatibility fixture");
        let error = match tau_core::AgentStore::open(temporary.path()) {
            Ok(_) => panic!("pre-observation journal must not decode"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("missing field `observation_id`")
                || error.to_string().contains("final_status_disposition"),
            "unexpected legacy journal rejection: {error}"
        );
        expected
    };
    let Event::ProviderResponseFinishedReported(pre_transport) =
        load("legacy-responses-pre-transport")
    else {
        panic!("pre-transport fixture must be a provider-finished event")
    };
    let backend = pre_transport.backend.expect("legacy backend");
    assert_eq!(backend.kind, ProviderBackendKind::Responses);
    assert_eq!(backend.transport, ProviderBackendTransport::HttpSse);
    assert!(!backend.stale_chain_fallback);
    assert_eq!(pre_transport.originator, tau_proto::PromptOriginator::User);

    let Event::ProviderResponseFinishedReported(stale) = load("legacy-websocket-stale-chain")
    else {
        panic!("stale-chain fixture must be a provider-finished event")
    };
    let backend = stale.backend.expect("stale-chain backend");
    assert_eq!(backend.transport, ProviderBackendTransport::Websocket);
    assert!(backend.stale_chain_fallback);
    assert_eq!(
        stale.ws_pool_delta,
        Some(tau_proto::WsPoolDelta {
            upgrades: 1,
            silent_reconnects: 1,
        })
    );
    let ContextItem::Message(message) = &stale.output_items[0] else {
        panic!("legacy output message")
    };
    assert!(message.responses_raw_json.is_some());
}

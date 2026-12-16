use tau_config::settings::{AgentRole, ProviderCacheMaxIdle};

use super::*;
use crate::harness::provider_terminal_timing::ProviderTerminalTimingSnapshot;
use crate::harness::{
    DisabledRoleReason, provider_report_ownership, provider_response, terminal_response_projection,
};
use crate::provider_cache_residency::{ProviderCacheResidency, tests as cache_fixtures};
use crate::{event_log as path_crate_event_log, extension as path_crate_extension};

fn submitted(prompt_id: &str) -> Event {
    Event::ProviderPromptSubmittedReported(tau_proto::ProviderPromptSubmitted {
        agent_prompt_id: prompt_id
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        originator: tau_proto::PromptOriginator::User,
    })
}

fn prompt_submission_events(
    harness: &Harness,
) -> Vec<(Option<tau_proto::ConnectionId>, tau_proto::EventName)> {
    let mut events = Vec::new();
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = harness.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if matches!(
            entry.event,
            Event::ProviderPromptSubmittedReported(_) | Event::ProviderPromptSubmitted(_)
        ) {
            events.push((entry.source, entry.event.name()));
        }
    }
    events
}

fn committed_events(harness: &Harness) -> Vec<(Option<tau_proto::ConnectionId>, Event)> {
    let mut events = Vec::new();
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = harness.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        events.push((entry.source, entry.event));
    }
    events
}

fn publish_terminal_accounting_report(
    usage: Option<tau_proto::ProviderTokenUsage>,
) -> tau_proto::ProviderResponseFinished {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    seed_agent_thinking(&mut harness, &cid, "accounting-prompt");
    harness.prompt_coordination.prompt_runtime.agents.insert(
        "accounting-prompt"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        cid.clone(),
    );
    harness.provider_runtime.pending_prompts.insert(
        "accounting-prompt"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    harness.prompt_coordination.prompt_runtime.models.insert(
        "accounting-prompt"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        "provider/model".into(),
    );
    harness
        .prompt_coordination
        .prompt_runtime
        .estimated_cost_rates
        .insert(
            "accounting-prompt"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            tau_proto::ESTIMATED_API_COST_FALLBACK,
        );
    let mut report = super::dispatch::provider_text_response(
        &"accounting-prompt"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::parse_agent_id("spoofed"),
        "done",
    );
    report.usage = usage;
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(report.into()),
        )
        .expect("accepted terminal report");

    assert!(
        committed_events(&harness)
            .into_iter()
            .any(|(source, event)| {
                source.as_deref() == Some(HARNESS_CONNECTION_ID)
                    && matches!(event, Event::ProviderResponseFinished(_))
            })
    );
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    harness.shutdown().expect("shutdown");
    let snapshot =
        tau_core::AgentJournalSnapshot::capture(&temp.path().join("agents"), [agent_id.clone()])
            .expect("durable snapshot");
    snapshot
        .records(&agent_id)
        .expect("agent records")
        .find_map(|record| match record.expect("valid durable record").event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id.as_str() == "accounting-prompt" =>
            {
                Some(response)
            }
            _ => None,
        })
        .expect("durable canonical terminal")
}

/// Accepted terminal reports preserve absent accounting and distinguish it
/// from genuinely reported all-zero accounting through durable publication.
#[test]
fn finished_report_publication_distinguishes_absent_from_zero_accounting() {
    let absent = publish_terminal_accounting_report(None);
    assert_eq!(absent.usage, None);
    assert_eq!(absent.estimated_api_cost_rates, None);
    assert_eq!(absent.estimated_api_cost_increment, None);

    let zero = publish_terminal_accounting_report(Some(tau_proto::ProviderTokenUsage::default()));
    let usage = zero.usage.expect("present zero usage");
    assert_eq!(usage.model, Some("provider/model".into()));
    assert_eq!(usage.prompt_sent_tokens, 0);
    assert_eq!(usage.prompt_cached_tokens, 0);
    assert_eq!(usage.response_received_tokens, 0);
    assert_eq!(
        zero.estimated_api_cost_rates,
        Some(tau_proto::ESTIMATED_API_COST_FALLBACK)
    );
    assert_eq!(
        zero.estimated_api_cost_increment,
        Some(tau_proto::EstimatedApiCost::from_picodollars(0))
    );
}

/// A configured Provider report is observable before its separately authored
/// canonical fact, and both records retain exact source authority.
#[test]
fn prompt_submitted_report_commits_before_harness_canonical_fact() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("provider"),
            submitted("prompt-1"),
            Some(true),
        )
        .expect("submit report");

    assert_eq!(
        prompt_submission_events(&harness),
        [
            (
                Some(crate::test_connection_id("provider")),
                tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED,
            ),
            (
                Some(crate::test_connection_id(HARNESS_CONNECTION_ID)),
                tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED,
            ),
        ]
    );
    assert!(
        harness
            .session_runtime
            .store
            .session_restore_events(harness.session_runtime.current_session_id.as_str())
            .expect("restore events")
            .is_empty(),
        "explicit persist=true must not make reports restore facts"
    );
}

/// Pre-Ready execution reports retain their complete `Emit` envelope and only
/// cross the generic commit/correlation boundary after activation.
#[test]
fn pre_ready_provider_execution_report_retains_persistence_envelope() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness
        .extensions
        .entries
        .get_mut("provider")
        .expect("provider")
        .state = path_crate_extension::ExtensionState::Handshaking;
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    let report = submitted("prompt-1");
    let expected_bytes = Harness::encoded_emit_size(&report, false);

    harness
        .handle_extension_event(
            "provider",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(report),
                persist: false,
            })),
        )
        .expect("stage report");
    let stage = &harness.extensions.activation_staging["provider"];
    assert_eq!(stage.retained_message_count, 1);
    assert_eq!(stage.retained_message_bytes, expected_bytes);
    assert!(prompt_submission_events(&harness).is_empty());

    harness
        .handle_extension_message(
            &crate::test_connection_id("provider"),
            TestMessage::Ready(Default::default()),
        )
        .expect("activate and drain report");
    assert!(matches!(
        prompt_submission_events(&harness).as_slice(),
        [
            (Some(report_source), reported),
            (Some(canonical_source), canonical),
        ] if report_source.as_str() == "provider"
            && reported == &tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED
            && canonical_source.as_str() == HARNESS_CONNECTION_ID
            && canonical == &tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED
    ));
    assert!(
        harness
            .session_runtime
            .store
            .session_restore_events(harness.session_runtime.current_session_id.as_str())
            .expect("restore events")
            .is_empty(),
        "the staged persist=false envelope must remain live-only"
    );
}

/// Canonical provider facts reject peer authorship, while an unconfigured
/// Provider-kind claim cannot submit the corresponding report.
#[test]
fn provider_execution_authority_is_default_deny() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_test_client(
        &mut harness,
        "kind-only-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_ready_configured_extension(
        &mut harness,
        "configured-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("configured-provider"),
    );

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("kind-only-provider"),
            submitted("prompt-1"),
            Some(false),
        )
        .expect("kind-only report");
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("configured-provider"),
            Event::ProviderPromptSubmitted(tau_proto::ProviderPromptSubmitted {
                agent_prompt_id: "prompt-1"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                originator: tau_proto::PromptOriginator::User,
            }),
            Some(false),
        )
        .expect("canonical spoof");

    assert!(prompt_submission_events(&harness).is_empty());
}

/// Cache diagnostics intentionally remain owner-valid after cancellation until
/// the eventual terminal response removes the prompt route.
#[test]
fn canceled_prompt_still_accepts_owned_cache_diagnostic() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    harness.prompt_coordination.canceled_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    let diagnostic = tau_proto::ProviderCacheMissDiagnostic {
        agent_prompt_id: "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        model: "provider/model".into(),
        originator: tau_proto::PromptOriginator::User,
        tool_choice: tau_proto::ToolChoice::default(),
        ws_pool_delta: None,
        input_tokens: 1,
        cached_tokens: 0,
        previous_input_tokens: 1,
        cacheable_input_tokens: 1,
        corrected_cache_efficiency: 0.0,
    };

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderCacheMissDiagnosticReported(diagnostic),
        )
        .expect("cache report");

    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    let mut found = false;
    while let Some(entry) = harness.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        found |= entry.source.as_deref() == Some(HARNESS_CONNECTION_ID)
            && matches!(entry.event, Event::ProviderCacheMissDiagnostic(_));
    }
    assert!(found);

    harness.provider_runtime.pending_prompts.remove("prompt-1");
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderCacheMissDiagnosticReported(tau_proto::ProviderCacheMissDiagnostic {
                agent_prompt_id: "prompt-1"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                model: "provider/model".into(),
                originator: tau_proto::PromptOriginator::User,
                tool_choice: tau_proto::ToolChoice::default(),
                ws_pool_delta: None,
                input_tokens: 2,
                cached_tokens: 0,
                previous_input_tokens: 1,
                cacheable_input_tokens: 2,
                corrected_cache_efficiency: 0.0,
            }),
        )
        .expect("post-closure cache report");
    let canonical_count = committed_events(&harness)
        .iter()
        .filter(|(_, event)| matches!(event, Event::ProviderCacheMissDiagnostic(_)))
        .count();
    assert_eq!(
        canonical_count, 1,
        "a report after route closure must remain observation-only"
    );
}

/// Registered UIs see headless alerts from the same runtime. Idle-gap and
/// repeat suppression only affect fan-out, not canonical facts or logging.
#[test]
fn severe_cache_miss_reaches_live_uis_and_records_every_incident() {
    use std::fs::File;

    use crate::ui_alert::{UiAlertKind, UiAlertListener, cache_miss_id};

    let temp = TempDir::new().expect("temp dir");
    crate::runtime_dir::with_runtime_dir(Some(temp.path()), || {
        let listeners = [
            UiAlertListener::bind().expect("first UI"),
            UiAlertListener::bind().expect("second UI"),
        ];
        assert!(crate::runtime_dir::ui_alerts_dir().starts_with(
            crate::runtime_dir::prepare_harnesses_dir().expect("masked runtime socket root")
        ));
        let mut harness = quiet_provider_harness(temp.path()).expect("harness");
        harness.session_runtime.exact_socket_session_required = true;
        connect_ready_configured_extension(
            &mut harness,
            "provider",
            "provider",
            tau_proto::ClientKind::Provider,
        );
        let cid = ensure_test_user_agent(&mut harness);
        let session = harness.session_runtime.current_session_id.clone();
        let agent = harness.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .clone()
            .expect("source identity");
        let log_path = crate::extension::harness_log_path(temp.path(), session.as_str());
        let ephemeral_cid = harness
            .try_create_preview_agent(&harness.config.selected_role.clone())
            .expect("ephemeral agent");
        let ephemeral_agent = harness.agent_runtime.agent_registry.agents[&ephemeral_cid]
            .identity
            .agent_id
            .clone()
            .expect("ephemeral identity");
        std::fs::create_dir_all(log_path.parent().expect("session logs"))
            .expect("create session logs");
        let file = File::create(&log_path).expect("create harness log");
        let subscriber = tracing_subscriber::fmt()
            .with_writer(file)
            .without_time()
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let start = Instant::now();
            for (cid, prompt, elapsed_secs, reusable, cached) in [
                (&cid, "small", 0, 8192, 0),
                (&cid, "healthy", 1, 65536, 35000),
                (&ephemeral_cid, "ephemeral-healthy", 301, 65536, 35000),
                (&cid, "idle", 302, 22528, 3968),
                (&ephemeral_cid, "ephemeral", 303, 22528, 3968),
                (&cid, "boundary", 602, 22528, 3968),
                (&cid, "repeat", 603, 100352, 40000),
            ] {
                let mut request = cache_fixtures::prompt("provider", prompt);
                request.session_id = session.clone();
                request.agent_id = harness.agent_runtime.agent_registry.agents[cid]
                    .identity
                    .agent_id
                    .clone()
                    .expect("source identity");
                let id = request.agent_prompt_id.clone();
                harness
                    .prompt_coordination
                    .prompt_runtime
                    .agents
                    .insert(id.clone(), cid.clone());
                // The cadence comes from dispatch; no submitted report is
                // required.
                harness.track_provider_prompt_request(
                    &Event::AgentPromptCreated(request),
                    crate::test_connection_id("provider"),
                    start + Duration::from_secs(elapsed_secs),
                );
                harness
                    .handle_extension_event_inner(
                        &crate::test_connection_id("provider"),
                        Event::ProviderCacheMissDiagnosticReported(
                            tau_proto::ProviderCacheMissDiagnostic {
                                agent_prompt_id: id.clone(),
                                model: "provider/model".into(),
                                originator: tau_proto::PromptOriginator::User,
                                tool_choice: Default::default(),
                                ws_pool_delta: None,
                                input_tokens: reusable + 512,
                                cached_tokens: cached,
                                previous_input_tokens: reusable,
                                cacheable_input_tokens: reusable,
                                corrected_cache_efficiency: cached as f32 / reusable as f32,
                            },
                        ),
                    )
                    .expect("submit report");
                assert!(committed_events(&harness).iter().any(|(_, event)| {
                    matches!(
                        event,
                        Event::ProviderCacheMissDiagnostic(diagnostic)
                            if diagnostic.agent_prompt_id == id
                    )
                }));
            }
            let reply = |h: &mut Harness| {
                h.handle_authenticated_ui_prompt_submitted(
                    &crate::test_connection_id("reply-ui"),
                    tau_proto::UiPromptSubmitted {
                        response_schema: None,
                        delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(
                            Duration::from_secs(60),
                        )),
                        literal: true,
                        session_id: session.clone(),
                        text: "PRIVATE_REPLY".into(),
                        agent_id: agent.clone(),
                        message_class: tau_proto::PromptMessageClass::User,
                        originator: tau_proto::PromptOriginator::User,
                        ctx_id: None,
                    },
                )
                .expect("delayed reply");
            };
            // Only the second accepted input answers an outstanding request.
            reply(&mut harness);
            harness.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::AgentAttentionRequested(tau_proto::AgentAttentionRequested {
                    session_id: session.clone(),
                    agent_id: agent.clone(),
                    reason: "PRIVATE_REASON".into(),
                }),
            );
            reply(&mut harness);
        });
        let log = std::fs::read_to_string(log_path).expect("read harness log");
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("severe_cache_miss"))
                .count(),
            3,
            "{log}"
        );
        for listener in listeners {
            let mut incidents = Vec::new();
            let mut requested = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "missing alert; saw {incidents:?}"
                );
                let Some(alert) = listener.try_recv() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                assert_eq!(alert.session, session);
                let payload = serde_json::to_string(&alert).expect("encode alert");
                assert!(!payload.contains("PRIVATE_REASON") && !payload.contains("PRIVATE_REPLY"));
                match alert.kind {
                    UiAlertKind::Attention => {
                        assert_eq!(alert.agent, agent);
                        assert!(!requested);
                        requested = true;
                    }
                    UiAlertKind::AttentionCleared => {
                        assert!(requested);
                        assert_eq!(alert.agent, agent);
                        break;
                    }
                    UiAlertKind::CacheMiss {
                        prompt,
                        reusable,
                        cached,
                    } => {
                        assert_eq!((reusable, cached), (22528, 3968));
                        let id = cache_miss_id(&session, &prompt);
                        let ephemeral = prompt.as_str() == "ephemeral";
                        assert_eq!(
                            alert.agent,
                            if ephemeral { &ephemeral_agent } else { &agent }.clone()
                        );
                        assert_eq!(
                            log.lines().any(
                                |line| line.contains("severe_cache_miss") && line.contains(&id)
                            ),
                            !ephemeral,
                            "{log}"
                        );
                        incidents.push(prompt.to_string());
                    }
                }
            }
            assert_eq!(incidents, ["ephemeral", "boundary"]);
        }
        assert!(log.contains(&format!("cache-miss:{session}:idle")));
        assert!(log.contains(&format!("cache-miss:{session}:repeat")));
    });
}

/// Canceled terminals must be discarded before the aggregate projection clones
/// or concatenates potentially large provider output.
#[test]
fn canceled_terminal_skips_terminal_output_projection() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let prompt_id = "prompt-canceled-large"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId");
    harness
        .prompt_coordination
        .canceled_prompts
        .insert(prompt_id.clone());
    terminal_response_projection::take_projection_passes();

    harness
        .handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: prompt_id,
            agent_id: tau_proto::AgentId::parse("discarded").expect("agent id"),
            output_items: vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "large discarded output".repeat(64 * 1024),
                }],
                phase: None,
                responses_raw_json: None,
            })],
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            usage: None,
            originator: tau_proto::PromptOriginator::User,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
        .expect("canceled terminal");

    assert_eq!(terminal_response_projection::take_projection_passes(), 0);
}

/// The exact live Provider owner consumes a refresh terminal and derives one
/// harness-canonical content-free fact.
#[test]
fn cache_refresh_terminal_requires_exact_provider_owner() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let refresh_id =
        tau_proto::ProviderCacheRefreshId::parse("pcr-harness-test").expect("refresh id");
    harness
        .provider_runtime
        .cache_residency
        .install_active_for_test(crate::test_connection_id("provider"), refresh_id.clone());

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderCacheRefreshFinishedReported(tau_proto::ProviderCacheRefreshFinished {
                refresh_id: refresh_id.clone(),
                status: tau_proto::ProviderCacheRefreshStatus::Succeeded,
            }),
        )
        .expect("cache refresh report");
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_none(),
        "authenticated terminal must consume active ownership"
    );

    let canonical = committed_events(&harness)
        .into_iter()
        .filter(|(_, event)| {
            matches!(
                event,
                Event::ProviderCacheRefreshFinished(finished)
                    if finished.refresh_id == refresh_id
            )
        })
        .count();
    assert_eq!(canonical, 1);

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderCacheRefreshFinishedReported(tau_proto::ProviderCacheRefreshFinished {
                refresh_id,
                status: tau_proto::ProviderCacheRefreshStatus::Succeeded,
            }),
        )
        .expect("duplicate report");
    let canonical = committed_events(&harness)
        .into_iter()
        .filter(|(_, event)| matches!(event, Event::ProviderCacheRefreshFinished(_)))
        .count();
    assert_eq!(canonical, 1, "duplicate terminal remains observation-only");
}

/// Concurrent foreground cohorts form a union; settling one cohort cannot close
/// the other cohort's finite opportunity.
#[test]
fn cache_refresh_tool_windows_union_concurrent_cohorts() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let first = tau_proto::ToolCallId::from("first");
    let second = tau_proto::ToolCallId::from("second");
    harness.extend_cache_refresh_tool_window([first.clone()]);
    harness.extend_cache_refresh_tool_window([second.clone()]);
    assert_eq!(
        harness
            .provider_runtime
            .cache_refresh_tool_window_calls
            .len(),
        2
    );
    harness.clear_tool_call_tracking(first.as_str());
    assert_eq!(
        harness
            .provider_runtime
            .cache_refresh_tool_window_calls
            .len(),
        1
    );
    harness.clear_tool_call_tracking(second.as_str());
    assert!(
        harness
            .provider_runtime
            .cache_refresh_tool_window_calls
            .is_empty()
    );
}

/// Rejected role requests neither discard a scheduled refresh nor cancel one
/// already delivered to its Provider. An accepted edit still invalidates it.
#[test]
fn rejected_role_requests_preserve_cache_refresh() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness.provider_runtime.cache_residency =
        ProviderCacheResidency::runtime(tau_config::settings::ProviderCacheRefresh {
            enabled: true,
            max_idle_seconds: ProviderCacheMaxIdle::new(300).expect("valid idle"),
        });
    let provider = connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let ui = connect_test_client(&mut harness, "ui", tau_proto::ClientKind::Ui);
    let provider_id = crate::test_connection_id("provider");
    let ui_id = crate::test_connection_id("ui");
    let model = cache_fixtures::model("provider");
    for (prompt_id, usage) in [
        ("rejected-role-write", cache_fixtures::usage(0, 10)),
        ("rejected-role-read", cache_fixtures::usage(10, 0)),
    ] {
        let prompt = cache_fixtures::prompt("provider", prompt_id);
        let residency = &mut harness.provider_runtime.cache_residency;
        residency.track_prompt(provider_id.clone(), &prompt, Some(&model));
        residency.finish_prompt(&prompt.agent_prompt_id, true, Some(&usage));
    }
    harness.extend_cache_refresh_tool_window([tau_proto::ToolCallId::from("role-edit-cohort")]);

    let disabled_role = "disabled".to_owned();
    harness.config.disabled_role_reasons.insert(
        disabled_role.clone(),
        DisabledRoleReason {
            message: "missing required skill".to_owned(),
        },
    );
    let runtime_role = "last-runtime-role".to_owned();
    harness.config.available_roles.clear();
    harness
        .config
        .available_roles
        .insert(runtime_role.clone(), AgentRole::default());
    harness.config.selected_role = runtime_role.clone();
    let rejected = [
        Event::UiRoleSelect(tau_proto::UiRoleSelect {
            role: "unknown".to_owned(),
        }),
        Event::UiRoleSelect(tau_proto::UiRoleSelect {
            role: disabled_role.clone(),
        }),
        Event::UiRoleUpdate(tau_proto::UiRoleUpdate {
            role: disabled_role,
            action: tau_proto::UiRoleUpdateAction::SetEffort { effort: None },
        }),
        Event::UiRoleUpdate(tau_proto::UiRoleUpdate {
            role: runtime_role.clone(),
            action: tau_proto::UiRoleUpdateAction::Delete,
        }),
    ];
    for event in &rejected {
        ui.lock().expect("UI sink").clear();
        harness
            .handle_client_event_inner(&ui_id, event.clone())
            .expect("reject role request while scheduled");
        assert!(
            ui.lock().expect("UI sink").iter().any(|frame| matches!(
                peel_inner_event(&frame.frame),
                Some(Event::HarnessNotice(notice))
                    if notice.kind == tau_proto::notice_kind::UI_COMMAND_ERROR
            )),
            "expected an error reply for {event:?}"
        );
    }
    harness
        .provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    harness.process_cache_refresh_deadline();
    let refresh_id = provider
        .lock()
        .expect("provider sink")
        .iter()
        .find_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) => match delivery.event.as_ref() {
                Event::AgentCacheRefreshRequested(request) => Some(request.refresh_id.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("scheduled refresh survived rejected role requests");

    for event in rejected {
        harness
            .handle_client_event_inner(&ui_id, event)
            .expect("reject role request while active");
    }
    let cancellations = || {
        provider
            .lock()
            .expect("provider sink")
            .iter()
            .filter_map(|routed| match &routed.frame {
                HarnessOutputMessage::Deliver(delivery) => match delivery.event.as_ref() {
                    Event::AgentCacheRefreshCancelRequested(cancel) => {
                        Some((cancel.refresh_id.clone(), cancel.reason))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(cancellations().is_empty());

    harness
        .handle_client_event_inner(
            &ui_id,
            Event::UiRoleUpdate(tau_proto::UiRoleUpdate {
                role: runtime_role,
                action: tau_proto::UiRoleUpdateAction::SetTools {
                    tools: Some(vec![]),
                },
            }),
        )
        .expect("accept role update");
    assert_eq!(
        cancellations(),
        vec![(
            refresh_id,
            tau_proto::ProviderCacheRefreshCancelReason::PolicyChanged
        )]
    );
}

/// Qualifying evidence traverses the real harness window/deadline dispatcher,
/// sends the exact prefix only to its captured Provider, and retains ownership
/// through cohort cancellation until the authenticated terminal.
#[test]
fn cache_refresh_vertical_dispatch_is_direct_and_terminal_owned() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let debug_log = harness
        .enable_debug_log(&temp.path().join("cache-refresh-debug"))
        .expect("enable debug log");
    harness.provider_runtime.cache_residency =
        ProviderCacheResidency::runtime(tau_config::settings::ProviderCacheRefresh {
            enabled: true,
            max_idle_seconds: ProviderCacheMaxIdle::new(300).expect("valid idle"),
        });
    let provider = connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let observer = connect_test_client(&mut harness, "observer", tau_proto::ClientKind::Ui);
    let model = cache_fixtures::model("provider");
    let mut write = cache_fixtures::prompt("provider", "vertical-write");
    write.system_prompt = "private stable cache prefix".to_owned();
    write.hosted_tools = cache_fixtures::hosted_tools();
    let mut read = cache_fixtures::prompt("provider", "vertical-read");
    read.system_prompt = write.system_prompt.clone();
    read.hosted_tools = write.hosted_tools.clone();
    harness.provider_runtime.cache_residency.track_prompt(
        crate::test_connection_id("provider"),
        &write,
        Some(&model),
    );
    harness.provider_runtime.cache_residency.finish_prompt(
        &write.agent_prompt_id,
        true,
        Some(&cache_fixtures::usage(0, 10)),
    );
    harness.provider_runtime.cache_residency.track_prompt(
        crate::test_connection_id("provider"),
        &read,
        Some(&model),
    );
    harness.provider_runtime.cache_residency.finish_prompt(
        &read.agent_prompt_id,
        true,
        Some(&cache_fixtures::usage(10, 0)),
    );
    let foreground = tau_proto::ToolCallId::from("vertical-foreground");
    harness.extend_cache_refresh_tool_window([foreground.clone()]);
    harness
        .provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    provider.lock().expect("provider sink").clear();
    observer.lock().expect("observer sink").clear();

    harness.process_cache_refresh_deadline();

    let request = provider
        .lock()
        .expect("provider sink")
        .iter()
        .find_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) => match delivery.event.as_ref() {
                Event::AgentCacheRefreshRequested(request) => Some(request.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("directed refresh request");
    assert_eq!(
        request.prompt,
        tau_proto::AgentPromptPrewarmRequested {
            agent_id: read.agent_id.clone(),
            session_id: read.session_id.clone(),
            system_prompt: read.system_prompt.clone(),
            context: read.context.clone(),
            tools: read.tools.clone(),
            hosted_tools: read.hosted_tools.clone(),
            model: Some(read.model.clone()),
            model_params: read.model_params,
            tool_choice: read.tool_choice,
            originator: read.originator.clone(),
        }
    );
    assert!(
        observer
            .lock()
            .expect("observer sink")
            .iter()
            .all(|routed| !matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if matches!(delivery.event.as_ref(), Event::AgentCacheRefreshRequested(_))
            ))
    );
    let mut changed_prefix = read.clone();
    changed_prefix.system_prompt = "changed Provider-visible system prefix".to_owned();
    provider.lock().expect("provider sink").clear();
    harness.preempt_cache_refresh_for_prompt(&changed_prefix);
    harness
        .runtime_io
        .bus
        .send_to(
            &crate::test_connection_id("provider"),
            Some(crate::harness::harness_connection_id()),
            HarnessOutputMessage::deliver(Event::AgentPromptCreated(changed_prefix.clone())),
        )
        .expect("real prompt delivery");
    harness.clear_tool_call_tracking(foreground.as_str());
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_some(),
        "cancel delivery alone retains ownership"
    );
    let ordered = provider
        .lock()
        .expect("provider sink")
        .iter()
        .filter_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) => match delivery.event.as_ref() {
                Event::AgentCacheRefreshCancelRequested(_) => Some(delivery.event.name()),
                Event::AgentPromptCreated(prompt) => {
                    assert_eq!(prompt.system_prompt, changed_prefix.system_prompt);
                    Some(delivery.event.name())
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ordered,
        vec![
            tau_proto::EventName::AGENT_CACHE_REFRESH_CANCEL_REQUESTED,
            tau_proto::EventName::AGENT_PROMPT_CREATED,
        ]
    );
    assert!(
        observer
            .lock()
            .expect("observer sink")
            .iter()
            .all(|routed| !matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if matches!(
                        delivery.event.as_ref(),
                        Event::AgentCacheRefreshRequested(_)
                            | Event::AgentCacheRefreshCancelRequested(_)
                    )
            )),
        "the observer must not receive either sensitive directed refresh event"
    );
    assert!(
        committed_events(&harness).into_iter().all(|(_, event)| {
            !matches!(
                event,
                Event::AgentCacheRefreshRequested(_) | Event::AgentCacheRefreshCancelRequested(_)
            )
        }),
        "sensitive refresh prefixes and correlation must stay out of generic diagnostics"
    );
    let jsonl = std::fs::read_to_string(debug_log).expect("read debug log");
    assert!(
        !jsonl.contains(&tau_proto::EventName::AGENT_CACHE_REFRESH_REQUESTED.to_string())
            && !jsonl
                .contains(&tau_proto::EventName::AGENT_CACHE_REFRESH_CANCEL_REQUESTED.to_string())
            && !jsonl.contains(request.refresh_id.as_str())
            && !jsonl.contains(&read.system_prompt)
            && !jsonl.contains(&changed_prefix.system_prompt),
        "refresh prefixes and cancellation correlation must stay out of debug JSONL"
    );
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderCacheRefreshFinishedReported(tau_proto::ProviderCacheRefreshFinished {
                refresh_id: request.refresh_id,
                status: tau_proto::ProviderCacheRefreshStatus::Cancelled,
            }),
        )
        .expect("terminal report");
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_none()
    );

    let mut deadline_read = cache_fixtures::prompt("provider", "vertical-deadline");
    deadline_read.system_prompt = read.system_prompt.clone();
    deadline_read.hosted_tools = read.hosted_tools.clone();
    harness.provider_runtime.cache_residency.track_prompt(
        crate::test_connection_id("provider"),
        &deadline_read,
        Some(&model),
    );
    harness.provider_runtime.cache_residency.finish_prompt(
        &deadline_read.agent_prompt_id,
        true,
        Some(&cache_fixtures::usage(10, 0)),
    );
    harness.extend_cache_refresh_tool_window([tau_proto::ToolCallId::from("deadline-cohort")]);
    harness
        .provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    harness.process_cache_refresh_deadline();
    harness
        .provider_runtime
        .cache_residency
        .force_active_expired_for_test();
    provider.lock().expect("provider sink").clear();
    harness.process_cache_refresh_deadline();
    assert!(provider.lock().expect("provider sink").iter().any(|routed| {
        matches!(
            &routed.frame,
            HarnessOutputMessage::Deliver(delivery)
                if matches!(
                    delivery.event.as_ref(),
                    Event::AgentCacheRefreshCancelRequested(cancel)
                        if cancel.reason == tau_proto::ProviderCacheRefreshCancelReason::Deadline
                )
        )
    }));
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_none()
    );

    for (id, usage) in [
        ("vertical-missing-write", cache_fixtures::usage(0, 10)),
        ("vertical-missing-read", cache_fixtures::usage(10, 0)),
    ] {
        let prompt = cache_fixtures::prompt("provider", id);
        harness.provider_runtime.cache_residency.track_prompt(
            crate::test_connection_id("missing-provider"),
            &prompt,
            Some(&model),
        );
        harness.provider_runtime.cache_residency.finish_prompt(
            &prompt.agent_prompt_id,
            true,
            Some(&usage),
        );
    }
    harness.extend_cache_refresh_tool_window([tau_proto::ToolCallId::from("missing-cohort")]);
    harness
        .provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    harness.process_cache_refresh_deadline();
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_none(),
        "empty directed delivery releases ownership"
    );

    let mut disconnect_read = cache_fixtures::prompt("provider", "vertical-disconnect");
    disconnect_read.system_prompt = read.system_prompt.clone();
    disconnect_read.hosted_tools = read.hosted_tools.clone();
    harness.provider_runtime.cache_residency.track_prompt(
        crate::test_connection_id("provider"),
        &disconnect_read,
        Some(&model),
    );
    harness.provider_runtime.cache_residency.finish_prompt(
        &disconnect_read.agent_prompt_id,
        true,
        Some(&cache_fixtures::usage(10, 0)),
    );
    harness.extend_cache_refresh_tool_window([tau_proto::ToolCallId::from("disconnect-cohort")]);
    harness
        .provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    harness.process_cache_refresh_deadline();
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_some()
    );
    harness.unregister_connection_tools_for_disconnect(&crate::test_connection_id("provider"));
    assert!(
        harness
            .provider_runtime
            .cache_residency
            .next_deadline()
            .is_none(),
        "authenticated disconnect releases exact ownership"
    );
}

/// Submitted and updated observations still commit after cancellation, but the
/// canceled prompt cannot derive canonical execution facts.
#[test]
fn canceled_submitted_and_updated_reports_are_observation_only() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    harness.prompt_coordination.canceled_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            submitted("prompt-1"),
        )
        .expect("submitted report");
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseUpdatedReported(tau_proto::ProviderResponseUpdated {
                agent_prompt_id: "prompt-1"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: crate::parse_agent_id("spoofed"),
                deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                    output_index: 0,
                    text: "ignored".to_owned(),
                    phase: None,
                }],
                compaction: None,
                status: None,
                response_stats: None,
                originator: tau_proto::PromptOriginator::User,
            }),
        )
        .expect("updated report");

    let events = committed_events(&harness)
        .iter()
        .map(|(_, event)| event.name())
        .collect::<Vec<_>>();
    assert!(events.contains(&tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED));
    assert!(events.contains(&tau_proto::EventName::PROVIDER_RESPONSE_UPDATED_REPORTED));
    assert!(!events.contains(&tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED));
    assert!(!events.contains(&tau_proto::EventName::PROVIDER_RESPONSE_UPDATED));
}

/// Typed provider-native tool status must survive owner validation only as a
/// transient provider update and must not mutate Tau tool counters.
#[test]
fn native_tool_status_republishes_without_tau_tool_accounting() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = tau_proto::AgentPromptId::parse("native-tool-prompt").expect("prompt id");
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    let before = {
        let execution = &harness.agent_runtime.agent_registry.agents[&cid].execution;
        (execution.tools_in_flight, execution.tools_total)
    };

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseUpdatedReported(tau_proto::ProviderResponseUpdated {
                agent_prompt_id: prompt_id,
                agent_id: crate::parse_agent_id("spoofed"),
                deltas: Vec::new(),
                compaction: None,
                status: Some(tau_proto::ProviderResponseStatusUpdate {
                    text: "Searching web…".to_owned(),
                    clear_response: false,
                    retry: None,
                    native_tool: Some(tau_proto::ProviderNativeToolStatusUpdate {
                        call_id: "ws_1".to_owned(),
                        tool_name: tau_proto::ToolName::new("web_search"),
                        display: tau_proto::ToolUseState {
                            status: tau_proto::ToolUseStatus::InProgress,
                            ..Default::default()
                        },
                        phase: tau_proto::ProviderNativeToolPhase::Started,
                    }),
                }),
                response_stats: None,
                originator: tau_proto::PromptOriginator::User,
            }),
        )
        .expect("native tool update report");

    let canonical = committed_events(&harness)
        .into_iter()
        .find_map(|(_, event)| match event {
            Event::ProviderResponseUpdated(update) => Some(update),
            _ => None,
        })
        .expect("canonical transient update");
    assert_eq!(
        canonical
            .status
            .and_then(|status| status.native_tool)
            .expect("native tool status")
            .call_id,
        "ws_1"
    );
    let after = &harness.agent_runtime.agent_registry.agents[&cid].execution;
    assert_eq!(after.tools_in_flight, before.0);
    assert_eq!(after.tools_total, before.1);
}

/// Raw update and terminal observations must remain independently available
/// while canonical derivation consumes the original large payload allocations
/// exactly once instead of cloning them at the report boundary.
#[test]
fn response_report_canonical_handoff_moves_large_payload_allocations() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let observer = connect_test_client(&mut harness, "observer", tau_proto::ClientKind::Ui);
    harness
        .handle_client_event(
            "observer",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: Vec::new(),
                live_selectors: vec![
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_UPDATED_REPORTED),
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_UPDATED),
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED_REPORTED),
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                ],
            })),
        )
        .expect("subscribe observer");
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = "ownership-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    seed_agent_thinking(&mut harness, &cid, prompt_id.as_str());
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    let _ = provider_report_ownership::take_snapshot();

    let update_text = "streaming-update-".repeat(16 * 1024);
    let update = tau_proto::ProviderResponseUpdated {
        agent_prompt_id: prompt_id.clone(),
        agent_id: crate::parse_agent_id("spoofed"),
        deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: update_text,
            phase: None,
        }],
        compaction: None,
        status: None,
        response_stats: None,
        originator: tau_proto::PromptOriginator::User,
    };
    let expected_raw_update =
        serde_json::to_vec(&Event::ProviderResponseUpdatedReported(update.clone()))
            .expect("encode expected raw update");
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseUpdatedReported(update),
        )
        .expect("updated report");

    let terminal_text = "terminal-output-".repeat(16 * 1024);
    let mut terminal =
        super::dispatch::provider_text_response(&prompt_id, crate::parse_agent_id("spoofed"), "");
    let ContextItem::Message(message) = terminal
        .output_items
        .first_mut()
        .expect("text response output")
    else {
        panic!("text response must contain one message");
    };
    let tau_proto::ContentPart::Text { text } = message
        .content
        .first_mut()
        .expect("text response message content")
    else {
        panic!("text response must contain ordinary text");
    };
    *text = terminal_text;
    let expected_raw_finished = serde_json::to_vec(&Event::ProviderResponseFinishedReported(
        terminal.clone().into(),
    ))
    .expect("encode expected raw terminal");
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(terminal.into()),
        )
        .expect("finished report");

    let ownership = provider_report_ownership::take_snapshot();
    assert_eq!(ownership.update_handoffs, 1);
    assert_eq!(ownership.finished_handoffs, 1);
    assert!(ownership.update_input.is_some());
    assert!(ownership.update_raw_projection.is_some());
    assert_eq!(
        ownership.update_input, ownership.update_canonical,
        "canonical update must receive the original delta vector"
    );
    assert_ne!(
        ownership.update_input, ownership.update_raw_projection,
        "raw update projection must own an independent delta vector"
    );
    assert!(ownership.update_text_input.is_some());
    assert!(ownership.update_text_raw_projection.is_some());
    assert_eq!(
        ownership.update_text_input, ownership.update_text_canonical,
        "canonical update must receive the original large text allocation"
    );
    assert_ne!(
        ownership.update_text_input, ownership.update_text_raw_projection,
        "raw update projection must own an independent large text allocation"
    );
    assert!(ownership.finished_input.is_some());
    assert!(ownership.finished_raw_projection.is_some());
    assert_eq!(
        ownership.finished_input, ownership.finished_canonical,
        "canonical terminal must receive the original output vector"
    );
    assert_ne!(
        ownership.finished_input, ownership.finished_raw_projection,
        "raw terminal projection must own an independent output vector"
    );
    assert!(ownership.finished_text_input.is_some());
    assert!(ownership.finished_text_raw_projection.is_some());
    assert_eq!(
        ownership.finished_text_input, ownership.finished_text_canonical,
        "canonical terminal must receive the original large text allocation"
    );
    assert_ne!(
        ownership.finished_text_input, ownership.finished_text_raw_projection,
        "raw terminal projection must own an independent large text allocation"
    );

    let events = committed_events(&harness);
    let raw_update = events
        .iter()
        .find_map(|(_, event)| match event {
            Event::ProviderResponseUpdatedReported(update) => Some(update),
            _ => None,
        })
        .expect("independent raw update observation");
    let canonical_update = events
        .iter()
        .find_map(|(_, event)| match event {
            Event::ProviderResponseUpdated(update) => Some(update),
            _ => None,
        })
        .expect("canonical update");
    assert_eq!(
        serde_json::to_vec(&raw_update.deltas).expect("encode raw update payload"),
        serde_json::to_vec(&canonical_update.deltas).expect("encode canonical update payload"),
        "provider-owned update bytes must remain unchanged"
    );

    let raw_finished = events
        .iter()
        .find_map(|(_, event)| match event {
            Event::ProviderResponseFinishedReported(finished) => Some(finished),
            _ => None,
        })
        .expect("independent raw terminal observation");
    let canonical_finished = events
        .iter()
        .find_map(|(_, event)| match event {
            Event::ProviderResponseFinished(finished) => Some(finished),
            _ => None,
        })
        .expect("canonical terminal");
    assert_eq!(
        serde_json::to_vec(&raw_finished.output_items).expect("encode raw terminal output"),
        serde_json::to_vec(&canonical_finished.output_items)
            .expect("encode canonical terminal output"),
        "provider-owned terminal output bytes must remain unchanged"
    );

    let observer_frames = observer.lock().expect("observer sink");
    let delivered = observer_frames
        .iter()
        .filter_map(|frame| frame.frame.delivered_event())
        .filter(|event| {
            matches!(
                event,
                Event::ProviderResponseUpdatedReported(_)
                    | Event::ProviderResponseUpdated(_)
                    | Event::ProviderResponseFinishedReported(_)
                    | Event::ProviderResponseFinished(_)
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        delivered
            .iter()
            .map(|event| event.name())
            .collect::<Vec<_>>(),
        vec![
            tau_proto::EventName::PROVIDER_RESPONSE_UPDATED_REPORTED,
            tau_proto::EventName::PROVIDER_RESPONSE_UPDATED,
            tau_proto::EventName::PROVIDER_RESPONSE_FINISHED_REPORTED,
            tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
        ],
        "raw and canonical wire facts must retain their exact relative order"
    );
    assert_eq!(
        serde_json::to_vec(delivered[0]).expect("encode delivered raw update"),
        expected_raw_update,
        "raw update wire event must remain byte-equivalent to provider input"
    );
    assert_eq!(
        serde_json::to_vec(delivered[2]).expect("encode delivered raw terminal"),
        expected_raw_finished,
        "raw terminal wire event must remain byte-equivalent to provider input"
    );
}

/// An update cannot use its provider-claimed agent id when the harness has no
/// prompt-to-agent correlation.
#[test]
fn response_update_without_harness_agent_identity_is_observation_only() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseUpdatedReported(tau_proto::ProviderResponseUpdated {
                agent_prompt_id: "prompt-1"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: crate::parse_agent_id("spoofed"),
                deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                    output_index: 0,
                    text: "ignored".to_owned(),
                    phase: None,
                }],
                compaction: None,
                status: None,
                response_stats: None,
                originator: tau_proto::PromptOriginator::User,
            }),
        )
        .expect("updated report");

    assert!(
        committed_events(&harness)
            .iter()
            .any(|(_, event)| matches!(event, Event::ProviderResponseUpdatedReported(_)))
    );
    assert!(
        committed_events(&harness)
            .iter()
            .all(|(_, event)| !matches!(event, Event::ProviderResponseUpdated(_)))
    );
}

/// A terminal report commits before a parked canonical response while terminal
/// route cleanup proceeds non-transactionally; release retains harness source.
#[test]
fn finished_report_parks_canonical_after_terminal_side_effects() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    seed_agent_thinking(&mut harness, &cid, "prompt-1");
    harness.prompt_coordination.prompt_runtime.agents.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        cid.clone(),
    );
    harness
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .in_flight_prompt = Some(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    harness
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .last_prompt_id = Some(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                super::dispatch::provider_text_response(
                    &"prompt-1"
                        .parse::<tau_proto::AgentPromptId>()
                        .expect("known-safe AgentPromptId must be valid"),
                    crate::parse_agent_id("spoofed"),
                    "done",
                )
                .into(),
            ),
        )
        .expect("finished report");
    assert!(
        !harness
            .provider_runtime
            .pending_prompts
            .contains_key("prompt-1"),
        "events={:?}, parked={:?}, notices={:?}",
        committed_events(&harness)
            .iter()
            .map(|(_, event)| event.name())
            .collect::<Vec<_>>(),
        harness
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| pending.event.name()),
        committed_events(&harness)
            .iter()
            .filter_map(|(_, event)| match event {
                Event::HarnessNotice(notice) => Some(notice.message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert!(committed_events(&harness).iter().any(|(source, event)| {
        source.as_deref() == Some("provider")
            && matches!(event, Event::ProviderResponseFinishedReported(_))
    }));
    assert!(
        committed_events(&harness)
            .iter()
            .all(|(_, event)| !matches!(event, Event::ProviderResponseFinished(_)))
    );

    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release canonical");
    assert!(committed_events(&harness).iter().any(|(source, event)| {
        source.as_deref() == Some(HARNESS_CONNECTION_ID)
            && matches!(event, Event::ProviderResponseFinished(_))
    }));
}

/// Tool-routing facts derived from a terminal report remain explicitly
/// harness-authored even when the requested tool is unavailable.
#[test]
fn finished_report_tool_rejection_successors_use_harness_source() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    seed_agent_thinking(&mut harness, &cid, "prompt-1");
    harness.prompt_coordination.prompt_runtime.agents.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        cid.clone(),
    );
    harness
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .in_flight_prompt = Some(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    harness
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .last_prompt_id = Some(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    let response = tau_proto::ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: crate::parse_agent_id("spoofed"),
        output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
            call_id: "missing-call".into(),
            name: tau_proto::ToolName::new("missing_tool"),
            tool_type: tau_proto::ToolType::Function,
            arguments: tau_proto::CborValue::Map(Vec::new()),
            raw_arguments_json: None,
            responses_envelope: None,
        })],
        stop_reason: tau_proto::ProviderStopReason::ToolCalls,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    let before_report = committed_events(&harness).len();

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(response.into()),
        )
        .expect("finished report");

    let derived = committed_events(&harness)
        .into_iter()
        .skip(before_report)
        .collect::<Vec<_>>();
    assert!(derived.iter().any(|(_, event)| matches!(
        event,
        Event::ToolRequest(_)
            | Event::ToolRejected(_)
            | Event::ToolError(_)
            | Event::ProviderToolError(_)
    )));
    for (source, event) in derived {
        let expected = match event {
            Event::ProviderResponseFinishedReported(_) => Some("provider"),
            Event::AgentPromptStarted(_)
            | Event::AgentPromptCreated(_)
            | Event::AgentOuterTurnStarted(_)
            | Event::AgentOuterTurnFinished(_) => None,
            _ => Some(HARNESS_CONNECTION_ID),
        };
        assert_eq!(
            source.as_deref(),
            expected,
            "terminal report or successor {:?} has wrong authority",
            event.name(),
        );
    }
}

/// Startup drains a downstream terminal publish error exactly once instead of
/// carrying it into an unrelated later runtime event.
#[test]
fn startup_connection_handling_surfaces_pending_publish_error_once() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness.runtime_io.publication.pending_error = Some(HarnessError::Participant(
        "terminal dispatch failed".to_owned(),
    ));

    let error = harness
        .handle_startup_from_connection(
            &crate::test_connection_id("unknown"),
            HarnessInputMessage::Ready(Default::default()),
        )
        .expect_err("startup must surface pending publish error");
    assert!(error.to_string().contains("terminal dispatch failed"));
    assert!(
        !harness
            .handle_startup_from_connection(
                &crate::test_connection_id("unknown"),
                HarnessInputMessage::Ready(Default::default()),
            )
            .expect("pending error was consumed")
    );
}

/// A required canonical journal failure cannot roll back terminal route cleanup
/// or the already committed report, and it prevents canonical broadcast/commit.
#[test]
fn finished_report_keeps_terminal_effects_when_canonical_store_fails() {
    let temp = TempDir::new().expect("temp dir");
    let state_dir = temp.path().join("state");
    let mut harness = quiet_provider_harness(&state_dir).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let observer = connect_test_client(&mut harness, "observer", tau_proto::ClientKind::Ui);
    harness
        .handle_client_event(
            "observer",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: Vec::new(),
                live_selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
            })),
        )
        .expect("subscribe observer");
    let cid = ensure_test_user_agent(&mut harness);
    seed_agent_thinking(&mut harness, &cid, "prompt-1");
    harness.prompt_coordination.prompt_runtime.agents.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        cid.clone(),
    );
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(
            "prompt-1"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
        );
        agent.dispatch.last_prompt_id = Some(
            "prompt-1"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
        );
    }
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    reject_next_semantic_admission(&harness);
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                super::dispatch::provider_text_response(
                    &"prompt-1"
                        .parse::<tau_proto::AgentPromptId>()
                        .expect("known-safe AgentPromptId must be valid"),
                    crate::parse_agent_id("spoofed"),
                    "done",
                )
                .into(),
            ),
        )
        .expect("finished report");

    let events = committed_events(&harness);
    assert!(events.iter().any(|(source, event)| {
        source.as_deref() == Some("provider")
            && matches!(event, Event::ProviderResponseFinishedReported(_))
    }));
    assert!(
        observer
            .lock()
            .expect("observer")
            .iter()
            .filter_map(|frame| peel_inner_event(&frame.frame))
            .all(|event| !matches!(event, Event::ProviderResponseFinished(_)))
    );
    assert!(
        !harness
            .provider_runtime
            .pending_prompts
            .contains_key("prompt-1")
    );
    assert!(
        harness
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("agent")
            .dispatch
            .in_flight_prompt
            .is_none()
    );
}

/// Ensures the private terminal timing observer records each ordinary
/// source-order phase once, correlates the immediately entered canonical
/// commit, and retains no response content or event identity.
#[test]
fn provider_terminal_timing_records_ordinary_terminal_source_order() {
    use crate::harness::provider_terminal_timing::ProviderTerminalStage;

    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = "timing-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    seed_agent_thinking(&mut harness, &cid, prompt_id.as_str());
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(prompt_id.clone());
        agent.dispatch.last_prompt_id = Some(prompt_id.clone());
    }
    harness
        .runtime_io
        .provider_terminal_timing
        .enable_for_test();

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                super::dispatch::provider_text_response(
                    &prompt_id,
                    crate::parse_agent_id("spoofed"),
                    "done",
                )
                .into(),
            ),
        )
        .expect("finished report");

    let timings = harness
        .runtime_io
        .provider_terminal_timing
        .take_completed_for_test();
    assert_eq!(timings.len(), 1);
    let timing = &timings[0];
    assert!(timing.canonical_commit.is_some());
    assert_eq!(timing.output_items_visited, 1);
    assert_eq!(timing.tool_calls_visited, 0);
    assert_eq!(timing.output_items_copied, 2);
    assert_eq!(timing.tool_calls_copied, 0);
    for stage in [
        ProviderTerminalStage::Projection,
        ProviderTerminalStage::Normalize,
        ProviderTerminalStage::Accounting,
        ProviderTerminalStage::Classification,
        ProviderTerminalStage::RetainedPlanClone,
        ProviderTerminalStage::CanonicalCandidateClone,
        ProviderTerminalStage::CanonicalEnqueue,
        ProviderTerminalStage::CommitGatedReducer,
    ] {
        assert!(timing.stage(stage).is_some(), "missing stage {stage:?}");
    }
    assert!(timing.stage(ProviderTerminalStage::EagerReducer).is_none());
    assert_eq!(
        timing.stage_order,
        [
            ProviderTerminalStage::Projection,
            ProviderTerminalStage::Normalize,
            ProviderTerminalStage::Accounting,
            ProviderTerminalStage::Classification,
            ProviderTerminalStage::RetainedPlanClone,
            ProviderTerminalStage::CanonicalCandidateClone,
            ProviderTerminalStage::CanonicalEnqueue,
            ProviderTerminalStage::CommitGatedReducer,
        ]
    );
    assert!(
        timing.unattributed <= timing.pipeline_total,
        "unattributed time must be nonnegative"
    );
}

/// Ensures disabled terminal timing does not traverse response content merely
/// to derive diagnostic counters.
#[test]
fn disabled_provider_terminal_timing_skips_diagnostic_payload_traversal() {
    let _ = provider_response::take_provider_terminal_timing_diagnostic_visits();
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = "disabled-timing-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    seed_agent_thinking(&mut harness, &cid, prompt_id.as_str());
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(prompt_id.clone());
        agent.dispatch.last_prompt_id = Some(prompt_id.clone());
    }
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                super::dispatch::provider_text_response(
                    &prompt_id,
                    crate::parse_agent_id("spoofed"),
                    "never inspected by disabled diagnostics",
                )
                .into(),
            ),
        )
        .expect("finished report");
    assert_eq!(
        provider_response::take_provider_terminal_timing_diagnostic_visits(),
        0,
        "disabled timing must not inspect response content"
    );
}

/// Production-admissible terminal shapes used only by the release timing
/// fixture.
#[derive(Clone, Copy)]
enum ProviderTerminalBenchmarkShape {
    /// One assistant text output item.
    Text,
    /// Assistant text plus a separate reasoning output item.
    MixedOutputItems,
    /// One tool-call terminal with a large provider-owned argument body.
    ToolCall,
}

impl ProviderTerminalBenchmarkShape {
    const ALL: [Self; 3] = [Self::Text, Self::MixedOutputItems, Self::ToolCall];

    const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::MixedOutputItems => "mixed-output-items",
            Self::ToolCall => "tool-call",
        }
    }
}

/// Builds one response shape without putting any of its content into benchmark
/// output.
fn provider_terminal_benchmark_response(
    prompt_id: &tau_proto::AgentPromptId,
    shape: ProviderTerminalBenchmarkShape,
    payload_bytes: usize,
) -> tau_proto::ProviderResponseFinished {
    let payload = "x".repeat(payload_bytes);
    match shape {
        ProviderTerminalBenchmarkShape::Text => super::dispatch::provider_text_response(
            prompt_id,
            crate::parse_agent_id("spoofed"),
            &payload,
        ),
        ProviderTerminalBenchmarkShape::MixedOutputItems => {
            let split = payload_bytes / 2;
            let mut response = super::dispatch::provider_text_response(
                prompt_id,
                crate::parse_agent_id("spoofed"),
                &payload[..split],
            );
            response
                .output_items
                .push(tau_proto::ContextItem::ReasoningText(
                    tau_proto::ReasoningTextItem {
                        kind: tau_proto::ReasoningTextKind::Full,
                        text: payload[split..].to_owned(),
                    },
                ));
            response
        }
        ProviderTerminalBenchmarkShape::ToolCall => tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: prompt_id.clone(),
            agent_id: crate::parse_agent_id("spoofed"),
            output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
                call_id: "benchmark-call".into(),
                name: tau_proto::ToolName::new("benchmark_tool"),
                tool_type: tau_proto::ToolType::Function,
                arguments: tau_proto::CborValue::Text(payload),
                raw_arguments_json: None,
                responses_envelope: None,
            })],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        },
    }
}

/// Runs one fresh current-owner terminal sample through raw admission and
/// canonical publication.
fn run_provider_terminal_benchmark_sample(
    shape: ProviderTerminalBenchmarkShape,
    payload_bytes: usize,
) -> ProviderTerminalTimingSnapshot {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = "benchmark-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    seed_agent_thinking(&mut harness, &cid, prompt_id.as_str());
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(prompt_id.clone());
        agent.dispatch.last_prompt_id = Some(prompt_id.clone());
    }
    harness
        .runtime_io
        .provider_terminal_timing
        .enable_for_test();
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                provider_terminal_benchmark_response(&prompt_id, shape, payload_bytes).into(),
            ),
        )
        .expect("finished report");
    let mut timings = harness
        .runtime_io
        .provider_terminal_timing
        .take_completed_for_test();
    assert_eq!(timings.len(), 1, "one accepted terminal sample");
    let timing = timings.pop().expect("one timing");
    assert!(
        timing.canonical_commit.is_some(),
        "unparked lane must enter the immediate canonical commit"
    );
    timing
}

/// Proves a parked canonical lane retains the raw report and records canonical
/// commit absence instead of charging delayed interceptor release to that
/// report.
fn assert_parked_provider_terminal_benchmark_lane() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let prompt_id = "benchmark-parked-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    seed_agent_thinking(&mut harness, &cid, prompt_id.as_str());
    harness
        .prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    harness
        .provider_runtime
        .pending_prompts
        .insert(prompt_id.clone(), crate::test_connection_id("provider"));
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(prompt_id.clone());
        agent.dispatch.last_prompt_id = Some(prompt_id.clone());
    }
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    harness
        .runtime_io
        .provider_terminal_timing
        .enable_for_test();
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                provider_terminal_benchmark_response(
                    &prompt_id,
                    ProviderTerminalBenchmarkShape::Text,
                    22,
                )
                .into(),
            ),
        )
        .expect("finished report");
    let mut timings = harness
        .runtime_io
        .provider_terminal_timing
        .take_completed_for_test();
    assert_eq!(timings.len(), 1, "one accepted parked terminal");
    assert!(
        timings
            .pop()
            .expect("one timing")
            .canonical_commit
            .is_none(),
        "parked canonical publication must be recorded as absent"
    );
    assert!(
        committed_events(&harness)
            .iter()
            .any(|(_, event)| matches!(event, Event::ProviderResponseFinishedReported(_))),
        "raw report must retain ordinary admission"
    );
    assert!(
        committed_events(&harness)
            .iter()
            .all(|(_, event)| !matches!(event, Event::ProviderResponseFinished(_))),
        "parked canonical response must not commit"
    );
}

/// Measures content-free terminal subphases over large production-admissible
/// shapes. It is ignored because it deliberately creates 450 fresh release-mode
/// harnesses; its TSV is evidence, not a pass/fail performance threshold.
#[test]
#[ignore = "release-only measurement fixture"]
fn benchmark_provider_terminal_subphase_scaling() {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;

    use crate::harness::provider_terminal_timing::ProviderTerminalStage;

    const BASELINE: &str = "b250fbbf09e3";
    const SIZES: [usize; 5] = [22, 64 * 1024, 256 * 1024, 1024 * 1024, 4 * 1024 * 1024];
    const REPETITIONS: usize = 30;
    const SEED: u64 = 0x5550_5550;

    let mut order = ProviderTerminalBenchmarkShape::ALL
        .into_iter()
        .flat_map(|shape| SIZES.into_iter().map(move |size| (shape, size)))
        .collect::<Vec<_>>();
    let mut rng = StdRng::seed_from_u64(SEED);
    println!();
    println!(
        "baseline\tseed\trepetition\tshape\tpayload_bytes\tcorrelation\toutput_items_visited\ttool_calls_visited\tresponse_bytes_visited\toutput_items_copied\ttool_calls_copied\tresponse_bytes_copied\tprojection_us\tnormalize_us\taccounting_us\tclassification_us\tretained_plan_clone_us\tcanonical_candidate_clone_us\tcanonical_enqueue_us\teager_reducer_us\tcommit_gated_reducer_us\tcanonical_commit_present\tcanonical_commit_us\tpipeline_total_us\tunattributed_us"
    );
    for repetition in 0..REPETITIONS {
        order.shuffle(&mut rng);
        for (shape, payload_bytes) in &order {
            let timing = run_provider_terminal_benchmark_sample(*shape, *payload_bytes);
            println!(
                "{BASELINE}\t{SEED}\t{repetition}\t{}\t{payload_bytes}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                shape.name(),
                timing.correlation,
                timing.output_items_visited,
                timing.tool_calls_visited,
                timing.response_bytes_visited,
                timing.output_items_copied,
                timing.tool_calls_copied,
                timing.response_bytes_copied,
                timing
                    .stage(ProviderTerminalStage::Projection)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::Normalize)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::Accounting)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::Classification)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::RetainedPlanClone)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::CanonicalCandidateClone)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::CanonicalEnqueue)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::EagerReducer)
                    .unwrap_or_default()
                    .as_micros(),
                timing
                    .stage(ProviderTerminalStage::CommitGatedReducer)
                    .unwrap_or_default()
                    .as_micros(),
                timing.canonical_commit.is_some(),
                timing.canonical_commit.unwrap_or_default().as_micros(),
                timing.pipeline_total.as_micros(),
                timing.unattributed.as_micros(),
            );
        }
    }
    assert_parked_provider_terminal_benchmark_lane();
}

/// Live subscribers receive terminal reports with provider-image bytes removed,
/// independently of terminal prompt correlation.
#[test]
fn finished_report_live_delivery_clears_provider_image_bytes() {
    assert_finished_report_live_delivery_clears_image_payload(false);
}

/// Known-key authority stays private even when generic live reports are
/// projected.
#[test]
fn finished_report_live_delivery_clears_provider_image_reference() {
    assert_finished_report_live_delivery_clears_image_payload(true);
}

/// Exercises the actual subscriber delivery path for both image
/// representations.
fn assert_finished_report_live_delivery_clears_image_payload(referenced: bool) {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let observer = connect_test_client(&mut harness, "observer", tau_proto::ClientKind::Ui);
    harness
        .handle_client_event(
            "observer",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: Vec::new(),
                live_selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED_REPORTED,
                )],
            })),
        )
        .expect("subscribe observer");
    let mut response = tau_proto::ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: "unknown-prompt"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: crate::parse_agent_id("spoofed"),
        output_items: vec![tau_proto::ContextItem::ToolResult(
            tau_proto::ToolResultItem {
                presentation: Default::default(),
                call_id: "image-call".into(),
                tool_type: tau_proto::ToolType::Function,
                status: tau_proto::ToolResultStatus::Success,
                output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                    "image".into(),
                )),
                provider_content: vec![tau_proto::ToolResultContentPart::Image(
                    tau_proto::ImageContent {
                        media_type: tau_proto::ImageMediaType::Png,
                        data: vec![1, 2, 3].into(),
                        width: 1,
                        height: 1,
                        detail: tau_proto::ImageDetail::High,
                    },
                )],
            },
        )],
        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    let key = "ab".repeat(12);
    if referenced {
        let tau_proto::ContextItem::ToolResult(result) = &mut response.output_items[0] else {
            panic!("tool result fixture");
        };
        result.provider_content = vec![tau_proto::ToolResultContentPart::ImageReference(
            tau_proto::ImageReference {
                blob: tau_proto::BlobDescriptor::new(
                    tau_proto::BlobKey::parse(key.clone()).expect("key"),
                    3,
                )
                .expect("descriptor"),
                media_type: tau_proto::ImageMediaType::Png,
                width: 1,
                height: 1,
                detail: tau_proto::ImageDetail::High,
            },
        )];
    }
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(response.into()),
        )
        .expect("finished report");

    let delivered = observer
        .lock()
        .expect("observer")
        .iter()
        .filter_map(|frame| peel_inner_event(&frame.frame))
        .find_map(|event| match event {
            Event::ProviderResponseFinishedReported(response) => Some(response.clone()),
            _ => None,
        })
        .expect("delivered terminal report");
    let tau_proto::ContextItem::ToolResult(result) = &delivered.output_items[0] else {
        panic!("tool result");
    };
    let image = result.provider_content[0]
        .inline_image()
        .expect("inline projection");
    assert!(image.data.is_empty());
    assert!(
        !serde_json::to_string(&delivered)
            .expect("delivered")
            .contains(&key)
    );
}

/// Stale-response termination derived from a committed report carries explicit
/// harness provenance rather than inheriting or dropping the provider source.
#[test]
fn stale_finished_report_termination_uses_harness_source() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    seed_agent_thinking(&mut harness, &cid, "prompt-1");
    harness.prompt_coordination.prompt_runtime.agents.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        cid.clone(),
    );
    {
        let agent = harness
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.dispatch.in_flight_prompt = Some(
            "prompt-1"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
        );
        agent.dispatch.last_prompt_id = Some(
            "newer-prompt"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
        );
    }
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            Event::ProviderResponseFinishedReported(
                super::dispatch::provider_text_response(
                    &"prompt-1"
                        .parse::<tau_proto::AgentPromptId>()
                        .expect("known-safe AgentPromptId must be valid"),
                    crate::parse_agent_id("spoofed"),
                    "stale",
                )
                .into(),
            ),
        )
        .expect("stale finished report");

    assert!(committed_events(&harness).iter().any(|(source, event)| {
        source.as_deref() == Some(HARNESS_CONNECTION_ID)
            && matches!(
                event,
                Event::AgentPromptTerminated(terminated)
                    if terminated.agent_prompt_id.as_str() == "prompt-1"
                        && terminated.reason == tau_proto::AgentPromptTerminationReason::Stale
            )
    }));
}

/// Interception replacement changes the committed report payload before prompt
/// correlation; dropping the next report prevents both commit and successor.
#[test]
fn provider_execution_report_replacement_and_drop_control_semantics() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-2"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            submitted("prompt-1"),
        )
        .expect("park report");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(submitted("prompt-2")))),
            })),
        )
        .expect("replace report");
    assert!(matches!(
        prompt_submission_events(&harness).as_slice(),
        [
            (_, reported),
            (_, canonical),
        ] if reported == &tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED
            && canonical == &tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED
    ));

    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            submitted("prompt-2"),
        )
        .expect("park second report");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("drop report");
    assert_eq!(prompt_submission_events(&harness).len(), 2);
}

/// A parked report retains the old configured logical instance and cannot
/// acquire authority from a replacement using the same connection/name.
#[test]
fn parked_stale_provider_execution_report_commits_without_successor() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    harness
        .handle_extension_event_inner(
            &crate::test_connection_id("provider"),
            submitted("prompt-1"),
        )
        .expect("park report");

    harness.handle_disconnect(&crate::test_connection_id("provider"));
    connect_ready_configured_extension(
        &mut harness,
        "provider",
        "provider",
        tau_proto::ClientKind::Provider,
    );
    harness
        .extensions
        .entries
        .get_mut("provider")
        .expect("replacement")
        .instance_id = 43.into();
    harness.provider_runtime.pending_prompts.insert(
        "prompt-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        crate::test_connection_id("provider"),
    );
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release stale report");

    assert!(matches!(
        prompt_submission_events(&harness).as_slice(),
        [(Some(source), name)]
            if source.as_str() == "provider"
                && name == &tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED
    ));
}

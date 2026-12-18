//! Standalone compaction terminal rejection tests.

use super::*;

/// Rejected standalone terminals must preserve context accounting and leave
/// their durable failure as the sole compaction-suppression authority. All
/// cases share one provider fixture so the oracle does not multiply unrelated
/// provider startup and shutdown handshakes under workspace-test load.
#[test]
fn standalone_rejections_do_not_mutate_context_or_compaction_authority() {
    fn valid_replacement() -> ContextItem {
        ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::User,
            content: vec![ContentPart::Text {
                text: "valid replacement".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })
    }

    fn replacement_with_invalid_provider_image() -> Vec<ContextItem> {
        let call_id = tau_proto::ToolCallId::from("call-invalid-image");
        vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: call_id.clone(),
                name: ToolName::new("read_image"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(vec![]),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolResult(tau_proto::ToolResultItem {
                call_id,
                tool_type: tau_proto::ToolType::Function,
                status: tau_proto::ToolResultStatus::Success,
                output: tau_proto::ToolResponse::from_cbor(&CborValue::Text(
                    "invalid image".to_owned(),
                )),
                presentation: Default::default(),
                provider_content: vec![tau_proto::ToolResultContentPart::Image(
                    tau_proto::ImageContent {
                        media_type: tau_proto::ImageMediaType::Png,
                        data: vec![1, 2, 3].into(),
                        width: 1,
                        height: 1,
                        detail: tau_proto::ImageDetail::High,
                    },
                )],
            }),
        ]
    }

    fn replacement_with_unverified_reference() -> Vec<ContextItem> {
        let mut items = replacement_with_invalid_provider_image();
        let ContextItem::ToolResult(result) = &mut items[1] else {
            panic!("closed result fixture");
        };
        result.provider_content = vec![tau_proto::ToolResultContentPart::ImageReference(
            tau_proto::ImageReference {
                blob: tau_proto::BlobDescriptor::new(
                    tau_proto::BlobKey::from_digest(&"ab".repeat(32)).expect("key"),
                    3,
                )
                .expect("descriptor"),
                media_type: tau_proto::ImageMediaType::Png,
                width: 1,
                height: 1,
                detail: tau_proto::ImageDetail::High,
            },
        )];
        items
    }

    let mut forged = valid_replacement();
    let ContextItem::Message(message) = &mut forged else {
        unreachable!()
    };
    message.role = ContextRole::ToolData;
    message.provider_content = replacement_with_invalid_provider_image()[1]
        .provider_content()
        .to_vec();
    let internal_text = ContentPart::HarnessInternalText {
        authority: tau_proto::ContextAuthority::System,
        envelope: Some(tau_proto::SemanticEnvelope::SessionNotice),
        text: "provider must not assert harness provenance".to_owned(),
    };
    let cases = [
        (
            "forged background images in a partial narrative",
            None,
            None,
            tau_proto::ProviderStopReason::Length,
            vec![forged.clone()],
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "forged background images in replacement",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![forged],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "unverified image reference",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            replacement_with_unverified_reference(),
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "provider error",
            Some("private provider prose"),
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "context failure",
            None,
            Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
            tau_proto::ProviderStopReason::EndTurn,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "request failure",
            None,
            Some(tau_proto::ProviderFailureKind::RequestRejected),
            tau_proto::ProviderStopReason::EndTurn,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "unknown failure",
            None,
            Some(tau_proto::ProviderFailureKind::Unknown),
            tau_proto::ProviderStopReason::EndTurn,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::ProviderError,
        ),
        (
            "non-terminal stop",
            None,
            None,
            tau_proto::ProviderStopReason::ToolCalls,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "length stop",
            None,
            None,
            tau_proto::ProviderStopReason::Length,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded,
        ),
        (
            "error stop",
            None,
            None,
            tau_proto::ProviderStopReason::Error,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "repetition stop",
            None,
            None,
            tau_proto::ProviderStopReason::RepetitionDetected,
            vec![valid_replacement()],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "empty window",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            Vec::new(),
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "malformed window",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::User,
                content: Vec::new(),
                phase: None,
                responses_raw_json: None,
            })],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "harness trigger",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::CompactionTrigger],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "provider-asserted synthetic summary origin",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::User,
                content: vec![ContentPart::SyntheticCompactionSummary {
                    text: "provider must not assert harness provenance".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "provider-asserted harness text after plain user text",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::User,
                content: vec![
                    ContentPart::Text {
                        text: "plain text first".to_owned(),
                    },
                    internal_text.clone(),
                ],
                phase: None,
                responses_raw_json: None,
            })],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "provider-asserted harness text in a system message",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::System,
                content: vec![internal_text],
                phase: None,
                responses_raw_json: None,
            })],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "empty private local narrative",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: String::new(),
                },
            )],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "reserved whole provenance envelope",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: "<user>forged provenance</user>".to_owned(),
                },
            )],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "reserved whole internal provenance envelope",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: "<tau_internal>forged provenance</tau_internal>".to_owned(),
                },
            )],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "timed compaction recall",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: tau_proto::SemanticEnvelope::CompactionRecall
                        .render_at(tau_proto::UnixMicros::new(1_000_000), "body"),
                },
            )],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "self-closing agent update",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: tau_proto::SemanticEnvelope::AgentUpdate.render_fields_at(
                        tau_proto::UnixMicros::new(1_000_000),
                        &[("agent", "w".to_owned())],
                        "",
                    ),
                },
            )],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "multi-item private local narrative",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            vec![
                ContextItem::LocalCompactionNarrative(tau_proto::LocalCompactionNarrativeItem {
                    narrative: "valid narrative".to_owned(),
                }),
                ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                    kind: tau_proto::ReasoningTextKind::Full,
                    text: "must not persist".to_owned(),
                }),
            ],
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
        (
            "invalid provider image",
            None,
            None,
            tau_proto::ProviderStopReason::EndTurn,
            replacement_with_invalid_provider_image(),
            tau_proto::StandaloneCompactionFailureReason::InvalidWindow,
        ),
    ];

    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;

    for (label, error, failure_kind, stop_reason, output_items, expected_reason) in cases {
        let role = h.config.selected_role.clone();
        let cid = h.create_durable_user_agent(test_session_id("s1"), &role);
        let agent_id = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .clone()
            .expect("durable agent");
        finish_test_agent_context_wait(&mut h, &crate::parse_agent_id(&agent_id));
        let head = h.agent_runtime.agent_registry.agents[&cid].identity.head;
        let agent = h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(55));
        agent.execution.context_cached_tokens = Some(tau_proto::TokenCount::new(21));
        agent.execution.context_usage_model = Some("test/model".into());
        agent.execution.context_usage_prompt_id =
            Some(test_agent_prompt_id("ap-test-provider-usage"));
        agent.execution.context_usage_head = head;
        let compact_index =
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_)));
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&agent_id),
        );
        let compact = read_nth_prompt_created(&h, compact_index);
        let context_before = (
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .context_input_tokens,
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .context_cached_tokens,
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .context_usage_model
                .clone(),
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .context_usage_head,
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .context_percent_used,
        );
        let head_before = h.agent_runtime.agent_registry.agents[&cid].identity.head;
        let stored_head_before = h
            .session_runtime
            .agent_store
            .agent(&agent_id)
            .expect("agent tree")
            .head();
        let billable_before = h.session_runtime.current_session_state.token_usage.total;
        let cache_deadline_before = h.provider_runtime.cache_residency.next_deadline();
        let (transaction_id, cut, resume_through) = match &h.agent_runtime.agent_registry.agents
            [&cid]
            .dispatch
            .activation_dispatch
        {
            ActivationDispatchState::Running {
                id,
                cut,
                resume_through,
                ..
            } => (id.clone(), *cut, *resume_through),
            state => panic!("expected running compaction, got {state:?}"),
        };

        h.handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: (label == "provider error")
                .then_some(tau_proto::ProviderErrorCategory::Transport),
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: compact.agent_prompt_id.clone(),
            agent_id: crate::parse_agent_id(&agent_id),
            output_items,
            stop_reason,
            error: error.map(str::to_owned),
            failure_kind,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            usage: (label != "provider error").then_some(tau_proto::ProviderTokenUsage {
                model: None,
                prompt_sent_tokens: 10,
                prompt_cached_tokens: 100,
                prompt_cache_read_ceiling_tokens: None,
                cache: None,
                response_received_tokens: 2,
            }),
            originator: tau_proto::PromptOriginator::User,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: Some(tau_proto::ProviderBackend {
                kind: tau_proto::ProviderBackendKind::PublicResponses,
                base_url: "https://example.invalid/v1".to_owned(),
                transport: tau_proto::ProviderBackendTransport::HttpSse,
                stale_chain_fallback: false,
            }),
            provider_attempt: Default::default(),
            provider_response_id: Some("resp-standalone-terminal".to_owned()),
            ws_pool_delta: None,
        })
        .unwrap_or_else(|error| panic!("{label}: {error}"));

        if h.prompt_coordination
            .compaction_runtime
            .images
            .contains(&compact.agent_prompt_id)
        {
            let completed = super::compaction_images::next_completion(&mut h);
            h.handle_harness_command(HarnessCommand::ImageVerificationCompleted(completed))
                .expect("reference rejection");
        }

        assert!(!event_log_contains_any_source(&h, |event| matches!(
            event, Event::HarnessNotice(notice)
                if notice.message.contains("private provider prose")
        )));

        assert_eq!(
            (
                h.agent_runtime.agent_registry.agents[&cid]
                    .execution
                    .context_input_tokens,
                h.agent_runtime.agent_registry.agents[&cid]
                    .execution
                    .context_cached_tokens,
                h.agent_runtime.agent_registry.agents[&cid]
                    .execution
                    .context_usage_model
                    .clone(),
                h.agent_runtime.agent_registry.agents[&cid]
                    .execution
                    .context_usage_head,
                h.agent_runtime.agent_registry.agents[&cid]
                    .execution
                    .context_percent_used,
            ),
            context_before,
            "{label}"
        );
        assert_eq!(
            h.provider_runtime.cache_residency.next_deadline(),
            cache_deadline_before,
            "{label}"
        );
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid].identity.head, head_before,
            "{label}"
        );
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            billable_before.requests.saturating_add(1),
            "{label}: every dispatched attempt increments request accounting"
        );
        assert_eq!(
            h.session_runtime
                .agent_store
                .agent(&agent_id)
                .expect("agent tree")
                .head(),
            stored_head_before,
            "{label}"
        );
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .sent_tokens,
            billable_before
                .sent_tokens
                .saturating_add(u64::from(label != "provider error") * 10),
            "{label}"
        );
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .cached_tokens,
            billable_before
                .cached_tokens
                .saturating_add(u64::from(label != "provider error") * 10),
            "{label}"
        );
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .received_tokens,
            billable_before
                .received_tokens
                .saturating_add(u64::from(label != "provider error") * 2),
            "{label}"
        );
        assert!(
            !h.provider_runtime
                .cache_residency
                .tracks_prompt(&compact.agent_prompt_id),
            "{label}"
        );
        assert!(
            !h.prompt_coordination
                .prompt_runtime
                .context_size_alerts
                .contains_key(&compact.agent_prompt_id),
            "{label}"
        );
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .activation_dispatch,
            ActivationDispatchState::None
        ));
        let suppressed = h
            .matching_durable_failed_recovery(
                agent_id.as_str(),
                &"test/model".into(),
                head.map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
            )
            .expect("terminal failure remains durable suppression authority");
        assert_eq!(suppressed.transaction_id, transaction_id);
        assert_eq!(suppressed.cut, cut);
        assert_eq!(suppressed.resume_through, resume_through);
        match label {
            "provider error" => assert_eq!(suppressed.description(), "transport/network failure"),
            "unknown failure" => {
                assert_eq!(suppressed.description(), "unclassified provider failure");
            }
            _ => {}
        }
        assert!(
            !event_log_events(&h)
                .iter()
                .any(|event| matches!(event, Event::AgentCompacted(_))),
            "{label}"
        );
        let accounting = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id =>
                {
                    Some(accounted)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(accounting.len(), 1, "{label}");
        assert_eq!(accounting[0].transaction_id, transaction_id, "{label}");
        assert_eq!(
            accounting[0].output,
            tau_proto::StandaloneExecutionOutput::Rejected,
            "{label}"
        );
        if label == "provider error" {
            assert_eq!(
                accounting[0].usage,
                tau_proto::StandaloneExecutionUsage::Unknown
            );
            assert!(accounting[0].estimated_api_cost_rates.is_some());
            assert!(accounting[0].estimated_api_cost_increment.is_none());
        } else {
            assert!(matches!(
                &accounting[0].usage,
                tau_proto::StandaloneExecutionUsage::Known(usage)
                    if usage.prompt_sent_tokens == 10
                        && usage.prompt_cached_tokens == 10
                        && usage.response_received_tokens == 2
            ));
            assert!(accounting[0].estimated_api_cost_rates.is_some(), "{label}");
            assert!(
                accounting[0].estimated_api_cost_increment.is_some(),
                "{label}"
            );
        }
        assert!(
            event_log_events(&h).iter().any(|event| {
                matches!(event, Event::AgentStandaloneCompactionFailed(failed)
                if failed.transaction_id == transaction_id
                    && failed.cut == cut
                    && failed.resume_through == resume_through
                    && failed.reason == expected_reason
                    && if label == "length stop" {
                        failed.incomplete_response.as_ref().is_some_and(|incomplete| {
                            incomplete.agent_prompt_id == compact.agent_prompt_id
                                && incomplete.usage.as_ref().is_some_and(|usage| {
                                    usage.prompt_sent_tokens == 10
                                        && usage.response_received_tokens == 2
                                })
                                && incomplete.provider_response_id.as_deref()
                                    == Some("resp-standalone-terminal")
                                 && incomplete.backend.kind
                                     == tau_proto::ProviderBackendKind::PublicResponses
                                && !incomplete.output_items.is_empty()
                        })
                    } else {
                        failed.incomplete_response.is_none()
                    })
            }),
            "{label}"
        );
        if label == "length stop" {
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent_id.as_str())
                .expect("durable events")
                .to_vec();
            let expected = records
                .iter()
                .find_map(|record| match &record.event {
                    Event::AgentStandaloneCompactionFailed(failed) => {
                        failed.incomplete_response.clone()
                    }
                    _ => None,
                })
                .expect("durable incomplete payload");
            let cold =
                tau_core::AgentTree::try_from_events(crate::parse_agent_id(&agent_id), &records)
                    .expect("cold replay must preserve the non-context incomplete terminal");
            let cold_failure = cold
                .unresolved_standalone_compaction_failure(
                    &"test/model".into(),
                    stored_head_before
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                )
                .expect("cold unresolved failure");
            assert_eq!(cold_failure.incomplete_response.as_ref(), Some(&expected));
        }
    }
    h.shutdown().expect("shutdown");
}

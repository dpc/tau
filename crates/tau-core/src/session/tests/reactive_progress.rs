use super::*;

/// Reactive progress reaches a prior suffix-preserving boundary identically
/// live and cold, then requires an owned inference checkpoint before
/// redispatch.
#[test]
fn reactive_progress_reaches_prior_suffix_preserving_boundary_live_and_cold() {
    let record = |seq, event| PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([0_u8; 16]),
        seq: PersistedAgentEventSeq::new(seq),
        source: None,
        event,
        parent: AgentEventParent::InheritHead,
        fold_semantics: crate::AgentJournalFoldSemantics::CommitOrder,
        recorded_at: tau_proto::UnixMicros::default(),
    };
    let user = |text: &str, inference_activation| {
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation,
            agent_id: agent_id(),
            text: text.to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        })
    };
    let mut live = AgentTree::from_events(agent_id(), &[]);
    let mut records = Vec::new();
    for event in [user("old prefix", false), user("preserved suffix", false)] {
        let persisted = record(records.len() as u64, event);
        live.apply_persisted_record(&persisted)
            .expect("append history");
        records.push(persisted);
    }
    let ids = live.branch_node_ids_from(live.head());
    let old_prefix = AgentHead::Node(ids[0]);
    let preserved_suffix = AgentHead::Node(ids[1]);
    let mut prior = compaction_start("ct-prior-logical-window");
    prior.cut = old_prefix;
    prior.resume_through = None;
    let persisted = record(
        records.len() as u64,
        Event::AgentStandaloneCompactionStarted(prior.clone()),
    );
    live.apply_persisted_record(&persisted)
        .expect("append prior start");
    records.push(persisted);
    let persisted = record(
        records.len() as u64,
        Event::AgentCompacted(tau_proto::AgentCompacted {
            effectiveness: None,
            compaction_input_bytes: None,
            original_input_tokens: None,
            compaction_output_tokens: None,
            agent_id: agent_id(),
            replacement_window: vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "prior summary".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
            transaction_id: prior.transaction_id,
            cut: old_prefix,
            suffix_end: preserved_suffix,
            compact_prompt_id: prior.compact_prompt_id,
            model: prior.model,
            operation: prior.operation,
        }),
    );
    live.apply_persisted_record(&persisted)
        .expect("append prior boundary");
    records.push(persisted);
    let activation_cut = AgentHead::Node(live.head().expect("prior boundary"));
    let persisted = record(records.len() as u64, user("retained activation", true));
    live.apply_persisted_record(&persisted)
        .expect("append activation");
    records.push(persisted);
    let through = AgentHead::Node(live.head().expect("activation"));
    let failed_prompt_id = "ap-reactive-prior-boundary"
        .parse::<tau_proto::AgentPromptId>()
        .expect("prompt id");
    let checkpoint = tau_proto::AgentInferenceDispatchStarted {
        agent_id: agent_id(),
        transaction_id: None,
        agent_prompt_id: failed_prompt_id.clone(),
        through,
        model: "provider/model".into(),
        operation: tau_proto::PromptOperation::Inference,
        activation_cut,
        output_length_continuation: None,
    };
    let persisted = record(
        records.len() as u64,
        Event::AgentInferenceDispatchStarted(checkpoint),
    );
    live.apply_persisted_record(&persisted)
        .expect("append rejected checkpoint");
    records.push(persisted);
    let persisted = record(
        records.len() as u64,
        Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: failed_prompt_id.clone(),
            agent_id: agent_id(),
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some("bounded".to_owned()),
            failure_kind: Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    );
    live.apply_persisted_record(&persisted)
        .expect("append rejection");
    records.push(persisted);
    let mut reactive = compaction_start("ct-reactive-prior-boundary");
    reactive.cut = preserved_suffix;
    reactive.resume_through = Some(through);
    reactive.trigger = tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
        failed_agent_prompt_id: failed_prompt_id.clone(),
    };
    let persisted = record(
        records.len() as u64,
        Event::AgentStandaloneCompactionStarted(reactive.clone()),
    );
    live.apply_persisted_record(&persisted)
        .expect("append reactive start");
    records.push(persisted);
    let suffix_end = AgentHead::Node(live.head().expect("reactive suffix end"));
    let persisted = record(
        records.len() as u64,
        Event::AgentCompacted(tau_proto::AgentCompacted {
            effectiveness: None,
            compaction_input_bytes: None,
            original_input_tokens: None,
            compaction_output_tokens: None,
            agent_id: agent_id(),
            replacement_window: vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "reactive summary".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
            transaction_id: reactive.transaction_id.clone(),
            cut: reactive.cut,
            suffix_end,
            compact_prompt_id: reactive.compact_prompt_id.clone(),
            model: reactive.model.clone(),
            operation: reactive.operation,
        }),
    );
    live.apply_persisted_record(&persisted)
        .expect("append reactive boundary");
    records.push(persisted);

    let replay = AgentTree::try_from_events(agent_id(), &records).expect("cold replay");
    for tree in [&live, &replay] {
        assert_eq!(
            tree.reactive_compaction_progress(&reactive.transaction_id),
            Some(ReactiveCompactionProgress::ReachedTargetCut)
        );
        assert_eq!(
            tree.reactive_compaction_source_prompt(&reactive.transaction_id),
            Some(&failed_prompt_id),
            "live and cold folds keep the exact rejected inference correlation"
        );
        assert!(matches!(
            tree.standalone_compaction_recovery(),
            Some(StandaloneCompactionRecovery::AwaitingCheckpoint {
                transaction_id,
                cut,
                through: owed_through,
                ..
            }) if transaction_id == reactive.transaction_id
                && cut == reactive.cut
                && owed_through
                    == AgentHead::Node(tree.head().expect("reactive boundary head"))
        ));
        let activation_node = match through {
            AgentHead::Node(node) => node,
            AgentHead::Root => unreachable!("activation is a transcript node"),
        };
        assert_eq!(
            tree.active_provider_window(tree.head())
                .transcript
                .iter()
                .filter(|(node, _)| *node == activation_node)
                .count(),
            1,
            "the rejected activating input remains exactly once in the provider window"
        );
    }

    let checkpoint = tau_proto::AgentInferenceDispatchStarted {
        agent_id: agent_id(),
        transaction_id: Some(reactive.transaction_id.clone()),
        agent_prompt_id: "ap-reactive-prior-boundary-resume"
            .parse()
            .expect("prompt id"),
        through: AgentHead::Node(live.head().expect("reactive boundary")),
        model: reactive.model.clone(),
        operation: tau_proto::PromptOperation::Inference,
        activation_cut: reactive.cut,
        output_length_continuation: None,
    };
    let persisted = record(
        records.len() as u64,
        Event::AgentInferenceDispatchStarted(checkpoint.clone()),
    );
    live.apply_persisted_record(&persisted)
        .expect("append owned inference checkpoint");
    records.push(persisted);
    let replay = AgentTree::try_from_events(agent_id(), &records).expect("checkpoint replay");
    for tree in [&live, &replay] {
        assert_eq!(
            tree.standalone_compaction_recovery(),
            Some(StandaloneCompactionRecovery::DispatchUncertain(
                checkpoint.clone()
            ))
        );
        assert_eq!(
            tree.reactive_compaction_progress(&reactive.transaction_id),
            None,
            "a committed checkpoint ends pending reactive progress"
        );
    }
}

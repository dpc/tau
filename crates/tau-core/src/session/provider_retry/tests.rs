//! Live/replay oracles for failed-attempt placement and successor ownership.

use super::*;

/// Appends a real journal record at the semantic owner and retains it for
/// replay.
fn append_retry_record(
    tree: &mut AgentTree,
    records: &mut Vec<PersistedAgentEvent>,
    event: Event,
    parent: AgentHead,
) {
    let seq = records.len() as u64;
    let record = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([seq as u8; 16]),
        seq: tree.next_event_seq(),
        source: None,
        fold_semantics: if matches!(event, Event::AgentInferenceDispatchStarted(_)) {
            AgentJournalFoldSemantics::InferenceDeferredInputV1
        } else {
            AgentJournalFoldSemantics::CommitOrder
        },
        event,
        parent: AgentEventParent::from_head(parent),
        recorded_at: UnixMicros::new(seq),
    };
    tree.apply_persisted_record(&record).expect("append");
    records.push(record);
}

/// Unknown interrupted outcomes preserve cadence without counting an observed
/// failure, on both sides of the prompt-start boundary and after cold replay.
#[test]
fn interrupted_provider_retry_preserves_failure_state_live_and_cold() {
    for materialized in [false, true] {
        let (agent_id, mut records, failed) = retry_fixture();
        let mut tree = AgentTree::try_from_events(agent_id.clone(), &records).expect("tree");
        let source = tree.inference_dispatches[&failed.agent_prompt_id]
            .checkpoint
            .clone();
        append_retry_record(
            &mut tree,
            &mut records,
            Event::ProviderAttemptFailed(failed.clone()),
            source.through,
        );
        let successor = tau_proto::AgentInferenceDispatchStarted {
            agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
            through: tree.head().map_or(AgentHead::Root, AgentHead::Node),
            ..source
        };
        append_retry_record(
            &mut tree,
            &mut records,
            Event::AgentInferenceDispatchStarted(successor.clone()),
            successor.through,
        );
        if materialized {
            let mut started = tree
                .prompt_started(&failed.agent_prompt_id)
                .expect("start")
                .clone();
            started.agent_prompt_id = successor.agent_prompt_id.clone();
            append_retry_record(
                &mut tree,
                &mut records,
                Event::AgentPromptStarted(started),
                successor.through,
            );
        }
        let interrupted = tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            agent_id: agent_id.clone(),
            agent_prompt_id: successor.agent_prompt_id.clone(),
            interrupted_retry: true,
            output_items: Vec::new(),
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some("interrupted unknown outcome".to_owned()),
            failure_kind: None,
            error_category: None,
            context_limit_telemetry: None,
            recovery_disposition: Default::default(),
            output_length_disposition: Default::default(),
            provider_attempt: Default::default(),
            automatic_compaction_decision: None,
            originator: PromptOriginator::User,
            usage: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
            compaction_input_bytes: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        };
        append_retry_record(
            &mut tree,
            &mut records,
            Event::ProviderResponseFinished(interrupted),
            successor.through,
        );
        let resumed = tau_proto::AgentInferenceDispatchStarted {
            agent_prompt_id: "retry-after-interruption".parse().expect("prompt"),
            through: tree.head().map_or(AgentHead::Root, AgentHead::Node),
            ..successor
        };
        append_retry_record(
            &mut tree,
            &mut records,
            Event::AgentInferenceDispatchStarted(resumed.clone()),
            resumed.through,
        );
        assert_eq!(
            tree.provider_episode_id(&resumed.agent_prompt_id),
            &failed.retry.episode_id
        );
        assert_eq!(
            tree.provider_retry_state(&resumed.agent_prompt_id),
            Some(&failed)
        );
        assert!(
            tree.provider_retry_source(&resumed.agent_prompt_id)
                .is_none()
        );
        assert_eq!(
            tree,
            AgentTree::try_from_events(agent_id, &records).expect("cold")
        );
    }
}

/// Builds a marked attempt with two later context inputs still behind its
/// placement barrier.
fn retry_fixture() -> (
    AgentId,
    Vec<PersistedAgentEvent>,
    tau_proto::ProviderAttemptFailed,
) {
    let agent_id = AgentId::parse("retry-agent").expect("agent");
    let prompt_id = tau_proto::AgentPromptId::parse("retry-first").expect("prompt");
    let input = |text: &str| {
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            discovery_context: None,
            agent_id: agent_id.clone(),
            text: text.to_owned(),
            inference_activation: true,
            message_class: Default::default(),
        })
    };
    let checkpoint = tau_proto::AgentInferenceDispatchStarted {
        agent_id: agent_id.clone(),
        transaction_id: None,
        agent_prompt_id: prompt_id.clone(),
        through: AgentHead::Node(NodeId::new(0)),
        model: "provider/model".into(),
        operation: tau_proto::PromptOperation::Inference,
        activation_cut: AgentHead::Root,
        output_length_continuation: None,
    };
    let started = tau_proto::AgentPromptStarted {
        compaction_recall_blob: None,
        agent_prompt_id: prompt_id.clone(),
        agent_id: agent_id.clone(),
        session_id: "retry-session".parse().expect("session"),
        model: checkpoint.model.clone(),
        model_params: None,
        outer_turn_id: None,
        operation: checkpoint.operation,
        originator: PromptOriginator::User,
        ctx_id: None,
    };
    let records = [
        input("initial"),
        Event::AgentInferenceDispatchStarted(checkpoint),
        Event::AgentPromptStarted(started),
        input("arrived during attempt"),
        input("also arrived during attempt"),
    ]
    .into_iter()
    .enumerate()
    .map(|(seq, event)| PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([seq as u8; 16]),
        seq: PersistedAgentEventSeq::new(seq as u64),
        source: None,
        event,
        parent: if seq == 0 {
            AgentEventParent::Root
        } else {
            AgentEventParent::Under(NodeId::new(0))
        },
        fold_semantics: if seq == 1 {
            AgentJournalFoldSemantics::InferenceDeferredInputV1
        } else {
            AgentJournalFoldSemantics::CommitOrder
        },
        recorded_at: UnixMicros::new(seq as u64),
    })
    .collect();
    let failed = tau_proto::ProviderAttemptFailed {
        dispatch_to_first_semantic_us: None,
        agent_id: agent_id.clone(),
        agent_prompt_id: prompt_id.clone(),
        retry: tau_proto::ProviderRetryPlan {
            incomplete_thinking: false,
            episode_id: prompt_id,
            successor_agent_prompt_id: "retry-second".parse().expect("successor"),
            failed_attempts: 1,
            previous_delay_millis: 10_000,
            current_delay_millis: 10_000,
            category: tau_proto::ProviderRetryCategory::Transport,
            delay_millis: 11_000,
            not_before_unix_millis: 20_000,
        },
        error: Some("connection interrupted".to_owned()),
        usage: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        backend: None,
        provider_response_id: Some("failed-response-not-chain-authority".to_owned()),
        ws_pool_delta: None,
    };
    (agent_id, records, failed)
}

/// Failure drains admitted inputs once, without inventing an assistant node or
/// giving a failed response ID provider-chain authority, in live and cold
/// folds.
#[test]
fn retry_failure_releases_context_without_assistant_output_live_and_replay() {
    let (agent_id, mut records, failed) = retry_fixture();
    let mut live = AgentTree::try_from_events(agent_id.clone(), &records).expect("attempt");
    assert_eq!(live.nodes().len(), 1);
    let record = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([5; 16]),
        seq: live.next_event_seq(),
        source: None,
        event: Event::ProviderAttemptFailed(failed.clone()),
        parent: AgentEventParent::Under(NodeId::new(0)),
        fold_semantics: AgentJournalFoldSemantics::CommitOrder,
        recorded_at: UnixMicros::new(5),
    };
    live.apply_persisted_record(&record).expect("failure");
    records.push(record);
    assert_eq!(live.nodes().len(), 3);
    assert!(
        !live
            .nodes()
            .iter()
            .any(|node| { matches!(node.entry, AgentEntry::AssistantResponse { .. }) })
    );
    assert_eq!(live.pending_inference_retry(), Some(&failed));
    for seq in [3, 4] {
        let node = live
            .node_for_durable_event_seq(PersistedAgentEventSeq::new(seq))
            .expect("released input");
        assert_eq!(
            live.node(node).expect("node").recorded_at,
            UnixMicros::new(seq)
        );
    }
    assert!(
        live.validate_event(&Event::ProviderAttemptFailed(failed))
            .is_err()
    );
    assert_eq!(
        live,
        AgentTree::try_from_events(agent_id, &records).expect("cold replay"),
    );
}

/// A pre-minted successor can cover new input, but cannot change the captured
/// model, episode cut, or claim the same attempt twice.
#[test]
fn retry_successor_preserves_episode_and_covers_new_context() {
    let (agent_id, records, failed) = retry_fixture();
    let mut tree = AgentTree::try_from_events(agent_id, &records).expect("attempt");
    tree.apply_event(&Event::ProviderAttemptFailed(failed.clone()));
    let source = tree.inference_dispatches[&failed.agent_prompt_id]
        .checkpoint
        .clone();
    let successor = tau_proto::AgentInferenceDispatchStarted {
        agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
        through: tree.head().map_or(AgentHead::Root, AgentHead::Node),
        ..source
    };
    tree.validate_event(&Event::AgentInferenceDispatchStarted(successor.clone()))
        .expect("refreshed successor");
    let mut wrong_model = successor.clone();
    wrong_model.model = "other/model".into();
    assert!(
        tree.validate_event(&Event::AgentInferenceDispatchStarted(wrong_model))
            .is_err()
    );
    tree.apply_event(&Event::AgentInferenceDispatchStarted(successor.clone()));
    assert!(tree.pending_inference_retry().is_none());
    assert!(
        tree.validate_event(&Event::AgentInferenceDispatchStarted(successor))
            .is_err()
    );
}

/// Standalone retries materialize fresh attempt IDs under the same immutable
/// transaction; retry closure neither creates replacement context nor changes
/// the transaction's original prompt identity.
#[test]
fn standalone_retry_keeps_transaction_identity_live_and_replay() {
    let (agent_id, mut records, failed) = retry_fixture();
    let start = tau_proto::AgentStandaloneCompactionStarted {
        compact_prompt_id: failed.agent_prompt_id.clone(),
        operation: tau_proto::PromptOperation::StandaloneCompaction,
        agent_id: agent_id.clone(),
        transaction_id: tau_proto::CompactionTransactionId::parse("retry-compaction")
            .expect("transaction"),
        cut: AgentHead::Node(NodeId::new(0)),
        resume_through: None,
        model: "provider/model".into(),
        originator: PromptOriginator::User,
        supersedes: None,
        trigger: tau_proto::StandaloneCompactionTrigger::Manual,
    };
    records.truncate(3);
    records[1].event = Event::AgentStandaloneCompactionStarted(start.clone());
    records[1].fold_semantics = AgentJournalFoldSemantics::CommitOrder;
    let Event::AgentPromptStarted(started) = &mut records[2].event else {
        panic!("fixture materialization");
    };
    started.operation = tau_proto::PromptOperation::StandaloneCompaction;
    let mut successor = started.clone();
    successor.agent_prompt_id = failed.retry.successor_agent_prompt_id.clone();
    let mut live = AgentTree::try_from_events(agent_id.clone(), &records).expect("standalone");
    for event in [
        Event::ProviderAttemptFailed(failed.clone()),
        Event::AgentPromptStarted(successor.clone()),
    ] {
        let seq = live.next_event_seq();
        let record = PersistedAgentEvent {
            trace_origin: None,
            observation_id: tau_proto::ObservationId::from_bytes([seq.get() as u8; 16]),
            seq,
            source: None,
            event,
            parent: AgentEventParent::Under(NodeId::new(0)),
            fold_semantics: AgentJournalFoldSemantics::CommitOrder,
            recorded_at: UnixMicros::new(seq.get()),
        };
        live.apply_persisted_record(&record).expect("live retry");
        records.push(record);
    }
    assert_eq!(live.nodes().len(), 1);
    assert!(live.pending_inference_retry().is_none());
    assert_eq!(
        live.provider_episode_id(&successor.agent_prompt_id),
        &start.compact_prompt_id,
    );
    assert_eq!(
        live.compaction_transactions[&start.transaction_id].started,
        start,
    );
    assert_eq!(
        live,
        AgentTree::try_from_events(agent_id, &records).expect("standalone retry replay"),
    );
}

/// Cancellation during backoff retires only the unclaimed retry and cannot
/// resurrect it through a later due callback or duplicate termination.
#[test]
fn canceled_retry_cannot_claim_successor() {
    let (agent_id, records, failed) = retry_fixture();
    let mut tree = AgentTree::try_from_events(agent_id.clone(), &records).expect("attempt");
    tree.apply_event(&Event::ProviderAttemptFailed(failed.clone()));
    let terminated = Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
        agent_id,
        agent_prompt_id: failed.agent_prompt_id.clone(),
        reason: tau_proto::AgentPromptTerminationReason::Canceled,
        originator: PromptOriginator::User,
        automatic_compaction_decision: None,
    });
    let record = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([6; 16]),
        seq: tree.next_event_seq(),
        source: None,
        event: terminated.clone(),
        parent: AgentEventParent::Under(NodeId::new(0)),
        fold_semantics: AgentJournalFoldSemantics::CommitOrder,
        recorded_at: UnixMicros::new(6),
    };
    tree.apply_persisted_record(&record)
        .expect("backoff cancellation");
    assert!(tree.pending_inference_retry().is_none());
    let successor = tau_proto::AgentInferenceDispatchStarted {
        agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
        through: tree.head().map_or(AgentHead::Root, AgentHead::Node),
        ..tree.inference_dispatches[&failed.agent_prompt_id]
            .checkpoint
            .clone()
    };
    assert!(
        tree.validate_event(&Event::AgentInferenceDispatchStarted(successor))
            .is_err()
    );
    let duplicate = PersistedAgentEvent {
        trace_origin: None,
        seq: tree.next_event_seq(),
        event: terminated,
        ..record
    };
    assert!(tree.apply_persisted_record(&duplicate).is_err());
}

/// An obligation follows the released input branch, not a sibling that merely
/// shares the original request's older transcript cut.
#[test]
fn retry_does_not_consume_sibling_branch() {
    let (agent_id, records, failed) = retry_fixture();
    let mut tree = AgentTree::try_from_events(agent_id, &records).expect("attempt");
    tree.apply_event(&Event::ProviderAttemptFailed(failed.clone()));
    tree.apply_event_at(AgentEventParent::Under(NodeId::new(0)), &records[0].event);
    assert!(tree.pending_inference_retry().is_none());
    let successor = tau_proto::AgentInferenceDispatchStarted {
        agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
        through: tree.head().map_or(AgentHead::Root, AgentHead::Node),
        ..tree.inference_dispatches[&failed.agent_prompt_id]
            .checkpoint
            .clone()
    };
    assert!(
        tree.validate_event(&Event::AgentInferenceDispatchStarted(successor))
            .is_err()
    );
}

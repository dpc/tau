//! Typed durable-store and exact fake-provider trace oracles for S8.

use std::collections::BTreeSet;

use tau_core::PersistedAgentEvent;
use tau_e2e_tests::DurableSessionSnapshot;
use tau_proto::{
    AccountingRuntimeId, AgentHead, AgentOuterTurnActivation, AgentOuterTurnDisposition,
    AgentPromptId, ContextItem, Event, EventName, NodeId, SessionId, ToolCallId,
};

use super::{Identities, agent_start_projection};
use crate::GateFixture;

/// Validates Boot A's exact typed membership, restore, and agent record counts.
pub(super) fn assert_snapshot_a(
    snapshot: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = identities
        .all()
        .into_iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    if snapshot
        .agent_events
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>()
        != expected
        || snapshot.session_events.len() != 2
        || snapshot.restore_events.len() != 2
        || snapshot.agent_events[&identities.main].len() != 25
        || snapshot.agent_events[&identities.worker].len() != 10
    {
        return Err(format!(
            "S8 Boot A durable record counts changed: session={}, restore={}, main={}, worker={}",
            snapshot.session_events.len(),
            snapshot.restore_events.len(),
            snapshot.agent_events[&identities.main].len(),
            snapshot.agent_events[&identities.worker].len()
        )
        .into());
    }
    for agent_id in identities.all() {
        let events = &snapshot.agent_events[agent_id];
        if events.first().is_none_or(|record| {
            record.seq.get() != 0
                || !matches!(
                    &record.event,
                    Event::AgentStarted(started) if &started.agent_id == agent_id
                )
        }) {
            return Err(format!("S8 durable creation prefix changed for {agent_id}").into());
        }
        if events
            .iter()
            .enumerate()
            .any(|(index, record)| record.seq.get() != index as u64)
        {
            return Err(format!("S8 durable sequence is not contiguous for {agent_id}").into());
        }
        let discovery = events
            .iter()
            .filter_map(|record| match &record.event {
                Event::AgentUserMessageInjected(value) => Some(value),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [delivery] = discovery.as_slice() else {
            return Err(format!("S8 expected one initial discovery receipt for {agent_id}").into());
        };
        if delivery.inference_activation
            || !delivery.text.is_empty()
            || delivery
                .discovery_context
                .as_ref()
                .is_none_or(|context| context.items.is_empty())
        {
            return Err(
                format!("S8 discovery must be passive and carry bodies for {agent_id}").into(),
            );
        }
    }
    assert_exact_event_names(snapshot, identities)?;
    let main_runtime = assert_lifecycle_pairs(
        &snapshot.agent_events[&identities.main],
        &identities.main,
        &snapshot.session_id,
        &[(&["ap-main-0", "ap-main-1"], 0), (&["ap-main-2"], 6)],
    )?;
    let worker_prompt = format!("ap-{}-0", identities.worker.as_str());
    let worker_runtime = assert_lifecycle_pairs(
        &snapshot.agent_events[&identities.worker],
        &identities.worker,
        &snapshot.session_id,
        &[(&[worker_prompt.as_str()], 0)],
    )?;
    if main_runtime != worker_runtime {
        return Err("S8 Boot A lifecycle facts used inconsistent runtime identities".into());
    }
    for (record, agent_id) in snapshot.session_events.iter().zip(identities.all()) {
        if !matches!(
            &record.event,
            Event::SessionAgentLoaded(loaded)
                if loaded.session_id == snapshot.session_id
                    && &loaded.agent_id == agent_id
                    && !loaded.ephemeral
        ) {
            return Err(format!("S8 durable membership record changed: {record:?}").into());
        }
    }
    let [request, started] = snapshot.restore_events.as_slice() else {
        unreachable!("record count checked above")
    };
    let call_id = ToolCallId::from("s8-agent-start");
    if !matches!(
        &request.event,
        Event::ToolRequest(value)
            if value.call_id == call_id
                && value.agent_id == identities.main
                && value.tool_name.as_str() == "agent_start"
                && agent_start_projection::arguments_match(&value.arguments)
    ) || !matches!(
        &started.event,
        Event::ToolStarted(value)
            if value.call_id == call_id
                && value.agent_id == identities.main
                && value.tool_name.as_str() == "agent_start"
                && agent_start_projection::arguments_match(&value.arguments)
    ) {
        return Err(format!(
            "S8 durable execution-restore records changed: {:?}",
            snapshot.restore_events
        )
        .into());
    }
    assert_durable_agent_start(snapshot, identities)?;
    assert_boot_a_agent_payloads(snapshot, identities)?;
    Ok(())
}

fn assert_exact_event_names(
    snapshot: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    use EventName as E;
    let main_expected = [
        E::AGENT_STARTED,
        E::AGENT_INITIALIZATION_CONTEXT_SET,
        E::AGENT_USER_INTERACTION_RECORDED,
        E::AGENT_ACTIVATION_QUEUED,
        E::AGENT_PROMPT_SUBMITTED,
        E::AGENT_USER_MESSAGE_INJECTED,
        E::AGENT_INFERENCE_DISPATCH_STARTED,
        E::AGENT_OUTER_TURN_STARTED,
        E::AGENT_PROMPT_STARTED,
        E::PROVIDER_RESPONSE_FINISHED,
        E::AGENT_TOOL_DISPATCH_OBSERVED,
        E::AGENT_MESSAGE_RECEIVED,
        E::AGENT_TOOL_TERMINAL_CLASSIFIED,
        E::PROVIDER_TOOL_RESULT,
        E::AGENT_INFERENCE_DISPATCH_STARTED,
        E::AGENT_PROMPT_STARTED,
        E::PROVIDER_RESPONSE_FINISHED,
        E::AGENT_OUTER_TURN_FINISHED,
        E::AGENT_MESSAGE_RECEIVED,
        E::AGENT_ACTIVATION_QUEUED,
        E::AGENT_INFERENCE_DISPATCH_STARTED,
        E::AGENT_OUTER_TURN_STARTED,
        E::AGENT_PROMPT_STARTED,
        E::PROVIDER_RESPONSE_FINISHED,
        E::AGENT_OUTER_TURN_FINISHED,
    ];
    let worker_expected = [
        E::AGENT_STARTED,
        E::AGENT_ACTIVATION_QUEUED,
        E::AGENT_PROMPT_SUBMITTED,
        E::AGENT_INITIALIZATION_CONTEXT_SET,
        E::AGENT_USER_MESSAGE_INJECTED,
        E::AGENT_INFERENCE_DISPATCH_STARTED,
        E::AGENT_OUTER_TURN_STARTED,
        E::AGENT_PROMPT_STARTED,
        E::PROVIDER_RESPONSE_FINISHED,
        E::AGENT_OUTER_TURN_FINISHED,
    ];
    for (agent_id, expected) in [
        (&identities.main, main_expected.as_slice()),
        (&identities.worker, worker_expected.as_slice()),
    ] {
        let actual = snapshot.agent_events[agent_id]
            .iter()
            .map(|record| record.event.name())
            .collect::<Vec<_>>();
        if actual != expected {
            return Err(
                format!("S8 durable event projection changed for {agent_id}: {actual:?}").into(),
            );
        }
    }
    Ok(())
}

fn assert_boot_a_agent_payloads(
    snapshot: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    let main = &snapshot.agent_events[&identities.main];
    let worker = &snapshot.agent_events[&identities.worker];
    if !matches!(
        &main[0].event,
        Event::AgentStarted(started)
            if started.agent_id == identities.main
                && started.parent_agent.is_none()
                && started.role == "deterministic-main"
                && started.display_name.is_none()
                && started.metadata.is_empty()
                && !started.ephemeral
    ) || !matches!(
        &main[1].event,
        Event::AgentInitializationContextSet(context)
            if context.agent_id == identities.main
                && context.session_id == snapshot.session_id
    ) || !matches!(
        &main[2].event,
        Event::AgentUserInteractionRecorded(value) if value.agent_id == identities.main
    ) || !matches!(
        &worker[0].event,
        Event::AgentStarted(started)
            if started.agent_id == identities.worker
                && started.parent_agent.as_ref() == Some(&identities.main)
                && started.role == "deterministic-worker"
                && started.display_name.is_none()
                && started.metadata.is_empty()
                && !started.ephemeral
    ) || !matches!(
        &worker[3].event,
        Event::AgentInitializationContextSet(context)
            if context.agent_id == identities.worker
                && context.session_id == snapshot.session_id
    ) {
        return Err("S8 exact durable creation payloads changed".into());
    }
    let main_prompts = main
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSubmitted(prompt) => Some(prompt),
            _ => None,
        })
        .collect::<Vec<_>>();
    let expected_main_prompts = [super::MAIN_PROMPT.to_owned()];
    if main_prompts.len() != expected_main_prompts.len()
        || main_prompts
            .iter()
            .zip(&expected_main_prompts)
            .enumerate()
            .any(|(index, (prompt, text))| {
                prompt.agent_id != identities.main
                    || !prompt.inference_activation
                    || &prompt.text != text
                    || prompt.internal_kind.is_some()
                    || prompt.originator != tau_proto::PromptOriginator::User
                    || prompt.display_name.as_deref() != Some("main")
                    || if index == 0 {
                        prompt.message_class != tau_proto::PromptMessageClass::User
                            || prompt.submission_source
                                != tau_proto::PromptSubmissionSource::HumanUi
                            || prompt.ctx_id.as_deref() != Some("s8-main")
                    } else {
                        prompt.message_class != tau_proto::PromptMessageClass::Internal
                            || prompt.submission_source
                                != tau_proto::PromptSubmissionSource::HarnessInternal
                            || prompt.ctx_id.is_some()
                    }
            })
        || !matches!(
            &worker[2].event,
            Event::AgentPromptSubmitted(prompt)
                if prompt.agent_id == identities.worker
                    && prompt.inference_activation
                    && prompt.text == super::WORKER_INITIAL
                    && prompt.message_class == tau_proto::PromptMessageClass::User
                    && prompt.internal_kind.is_none()
                    && matches!(
                        &prompt.originator,
                        tau_proto::PromptOriginator::Extension { name, query_id }
                            if name.as_str() == "__harness__" && query_id == "delegate-0"
                    )
                    && prompt.submission_source
                        == tau_proto::PromptSubmissionSource::HarnessInternal
                    && prompt.display_name.as_deref() == Some(identities.worker.as_str())
                    && prompt.ctx_id.is_none()
        )
        || !exact_text_response(
            &worker[8].event,
            &identities.worker,
            "worker boot-a complete",
            false,
        )
    {
        return Err("S8 exact durable prompt/worker payloads changed".into());
    }
    let messages = main
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentMessageReceived(message) => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    let expected_messages = [
        (tau_proto::AgentMessageKind::WatchWorkStatus, String::new()),
        (
            tau_proto::AgentMessageKind::WatchResponse,
            "worker boot-a complete".to_owned(),
        ),
    ];
    if messages.len() != expected_messages.len()
        || messages
            .iter()
            .zip(&expected_messages)
            .any(|(message, (kind, text))| {
                message.sender_id != identities.worker
                    || message.message_id.as_str().is_empty()
                    || message.sender_session_id.is_some()
                    || message.recipient_id != identities.main
                    || &message.kind != kind
                    || message.message.body() != text
                    || message.watch_provider_status.is_some()
            })
    {
        return Err("S8 exact durable watch-message payloads changed".into());
    }
    let states = messages
        .iter()
        .filter_map(|message| message.watch_work_status.as_ref())
        .collect::<Vec<_>>();
    let [initial] = states.as_slice() else {
        return Err("S8 exact durable work-status count changed".into());
    };
    if initial.session_id != snapshot.session_id
        || initial.subscription_id.is_empty()
        || !initial.initial
        || initial.work_status.phase() != tau_proto::AgentWorkStatusPhase::Unreported
        || initial.status_epoch != tau_proto::AgentWorkStatusEpoch::initial()
        || initial.work_status.title().is_some()
        || messages[1].watch_work_status.is_some()
    {
        return Err("S8 exact durable structured work status changed".into());
    }
    let text_responses = main
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(finished)
                if matches!(finished.output_items.as_slice(), [ContextItem::Message(_)]) =>
            {
                Some(&record.event)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let expected = ["worker start accepted", "worker completion observed"];
    if text_responses.len() != expected.len()
        || text_responses
            .iter()
            .zip(expected)
            .any(|(event, marker)| !exact_text_response(event, &identities.main, marker, true))
    {
        return Err("S8 exact durable main terminal payloads changed".into());
    }
    assert_inference_rounds(
        main,
        &identities.main,
        &[1, 4, 6],
        &[
            tau_proto::AgentHead::Root,
            tau_proto::AgentHead::Node(tau_proto::NodeId::new(3)),
            tau_proto::AgentHead::Node(tau_proto::NodeId::new(5)),
        ],
    )?;
    assert_inference_rounds(
        worker,
        &identities.worker,
        &[1],
        &[tau_proto::AgentHead::Root],
    )?;
    Ok(())
}

fn assert_inference_rounds(
    records: &[tau_core::PersistedAgentEvent],
    agent_id: &tau_proto::AgentId,
    through_nodes: &[u64],
    activation_cuts: &[tau_proto::AgentHead],
) -> Result<(), Box<dyn std::error::Error>> {
    let dispatches = records.iter().filter_map(|record| match &record.event {
        Event::AgentInferenceDispatchStarted(dispatch) => Some(dispatch),
        _ => None,
    });
    let prompts = records.iter().filter_map(|record| match &record.event {
        Event::AgentPromptStarted(prompt) => Some(prompt),
        _ => None,
    });
    let responses = records.iter().filter_map(|record| match &record.event {
        Event::ProviderResponseFinished(response) => Some(response),
        _ => None,
    });
    let rounds = dispatches.zip(prompts).zip(responses).collect::<Vec<_>>();
    if rounds.len() != through_nodes.len()
        || rounds.len() != activation_cuts.len()
        || rounds
            .iter()
            .zip(through_nodes.iter().zip(activation_cuts))
            .enumerate()
            .any(
                |(index, (((dispatch, prompt), response), (through, cut)))| {
                    &dispatch.agent_id != agent_id
                        || &prompt.agent_id != agent_id
                        || &response.agent_id != agent_id
                        || dispatch.agent_prompt_id != prompt.agent_prompt_id
                        || dispatch.agent_prompt_id != response.agent_prompt_id
                        || dispatch.agent_prompt_id.as_str()
                            != format!("ap-{}-{index}", agent_id.as_str())
                        || dispatch.transaction_id.is_some()
                        || dispatch.through
                            != tau_proto::AgentHead::Node(tau_proto::NodeId::new(*through))
                        || Some(dispatch.model.to_string()).as_deref() != Some("fake/test")
                        || dispatch.operation != tau_proto::PromptOperation::Inference
                        || &dispatch.activation_cut != cut
                        || prompt.model.to_string() != "fake/test"
                        || prompt.operation != tau_proto::PromptOperation::Inference
                        || !terminal_defaults(response)
                },
            )
    {
        return Err(format!("S8 inference round projection changed for {agent_id}").into());
    }
    Ok(())
}

fn exact_text_response(
    event: &Event,
    agent_id: &tau_proto::AgentId,
    text: &str,
    user_originator: bool,
) -> bool {
    matches!(
        event,
        Event::ProviderResponseFinished(finished)
            if &finished.agent_id == agent_id
                && finished.stop_reason == tau_proto::ProviderStopReason::EndTurn
                && terminal_defaults(finished)
                && if user_originator {
                    finished.originator == tau_proto::PromptOriginator::User
                } else {
                    matches!(
                        &finished.originator,
                        tau_proto::PromptOriginator::Extension { name, query_id }
                            if name.as_str() == "__harness__" && query_id == "delegate-0"
                    )
                }
                && matches!(
                    finished.output_items.as_slice(),
                    [ContextItem::Message(message)]
                        if message.role == tau_proto::ContextRole::Assistant
                            && matches!(
                                message.content.as_slice(),
                                [tau_proto::ContentPart::Text { text: actual }] if actual == text
                            )
                )
    )
}

fn terminal_defaults(finished: &tau_proto::ProviderResponseFinished) -> bool {
    finished.error.is_none()
        && finished.failure_kind.is_none()
        && finished.context_limit_telemetry.is_none()
        && finished.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
        && finished.compaction_original_input_tokens.is_none()
        && finished.compaction_output_tokens.is_none()
        && finished.backend.is_none()
        && finished.provider_response_id.is_none()
        && finished.ws_pool_delta.is_none()
        && finished.usage.is_none()
        && finished.estimated_api_cost_rates.is_none()
        && finished.estimated_api_cost_increment.is_none()
}

/// Verify the accepted start retains the concrete child, submitted role and
/// prompt statistics, with the full delegation prompt in its terminal display.
fn assert_durable_agent_start(
    snapshot: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    let call_id = ToolCallId::from("s8-agent-start");
    let main = &snapshot.agent_events[&identities.main];
    let calls = main
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            matches!(
                &record.event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_id == identities.main
                        && finished.stop_reason == tau_proto::ProviderStopReason::ToolCalls
                        && finished.originator == tau_proto::PromptOriginator::User
                        && terminal_defaults(finished)
                        && matches!(
                            finished.output_items.as_slice(),
                            [ContextItem::ToolCall(call)]
                                if call.call_id == call_id
                                    && call.name.as_str() == "agent_start"
                                    && agent_start_projection::arguments_match(&call.arguments)
                        )
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    let results = main
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            matches!(
                &record.event,
                Event::ProviderToolResult(result)
                    if result.call_id == call_id
                        && result.tool_name.as_str() == "agent_start"
                        && result.tool_type == tau_proto::ToolType::Function
                        && result.kind == tau_proto::ToolResultKind::Final
                        && result.provider_content.is_empty()
                        && result.originator == tau_proto::PromptOriginator::User
                        && agent_start_projection::result_ids_match(
                            &result.result,
                            &identities.main,
                            &identities.worker,
                        )
                        // Inspect the accepted-event producer, not just its
                        // display helper: the completed descriptor retains
                        // the submitted role, prompt stats and full intent.
                        && result.display.as_ref().is_some_and(|display| {
                            display.args == "deterministic-worker"
                                && display.info_chips == [format!("@{}", identities.worker)]
                                && display.stats == tau_proto::ToolUseStats {
                                    matches: None,
                                    lines: Some(1),
                                    bytes: Some(super::WORKER_PROMPT.len() as u64),
                                }
                                && display.status == tau_proto::ToolUseStatus::Success
                                && display.status_text == "ok"
                                && display.payload == Some(tau_proto::ToolUsePayload::Text {
                                    text: super::WORKER_PROMPT.to_owned(),
                                })
                        })
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    let ([call], [result]) = (calls.as_slice(), results.as_slice()) else {
        return Err(format!(
            "S8 durable agent_start call/result counts changed: call={calls:?}, result={results:?}"
        )
        .into());
    };
    if result <= call {
        return Err("S8 durable agent_start result preceded its call".into());
    }
    Ok(())
}

/// Validates Boot B's immutable prefixes and exact targeted-worker suffix.
pub(super) fn assert_snapshot_suffix(
    before: &DurableSessionSnapshot,
    after: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    if after.session_events != before.session_events
        || after.restore_events != before.restore_events
    {
        return Err("S8 resume changed membership or restore state".into());
    }
    let main_before = &before.agent_events[&identities.main];
    let main_after = &after.agent_events[&identities.main];
    let [main_initialization] = &main_after[main_before.len()..] else {
        return Err("S8 resume did not append exactly one main initialization replacement".into());
    };
    if !matches!(
        &main_initialization.event,
        Event::AgentInitializationContextSet(context)
            if context.agent_id == identities.main
                && context.session_id == after.session_id
    ) {
        return Err("S8 resumed main initialization replacement changed".into());
    }
    let worker_before = &before.agent_events[&identities.worker];
    let worker_after = &after.agent_events[&identities.worker];
    let suffix = &worker_after[worker_before.len()..];
    let previous_runtime = worker_before
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentOuterTurnStarted(started) => Some(started.runtime_id.clone()),
            _ => None,
        })
        .ok_or("S8 worker Boot A lifecycle start missing")?;
    let fresh_prompt = format!("ap-{}-1", identities.worker.as_str());
    let resumed_runtime = assert_lifecycle_pairs(
        suffix,
        &identities.worker,
        &after.session_id,
        &[(&[fresh_prompt.as_str()], 4)],
    )?;
    if resumed_runtime == previous_runtime {
        return Err("S8 cold resume reused its Boot A accounting runtime identity".into());
    }
    let [
        initialization,
        interaction,
        activation,
        notice,
        prompt,
        dispatch,
        outer_start,
        started,
        response_record,
        outer_finish,
    ] = suffix
    else {
        return Err(format!(
            "S8 worker durable suffix has {} records instead of ten: {:?}",
            suffix.len(),
            suffix
                .iter()
                .map(|record| record.event.name())
                .collect::<Vec<_>>()
        )
        .into());
    };
    if !matches!(
        &initialization.event,
        Event::AgentInitializationContextSet(context)
            if context.agent_id == identities.worker
                && context.session_id == after.session_id
    ) || !matches!(
        &interaction.event,
        Event::AgentUserInteractionRecorded(value) if value.agent_id == identities.worker
    ) || !matches!(
        &activation.event,
        Event::AgentActivationQueued(value)
            if value.kind == tau_proto::ActivationKind::VisibleUser
                && value.source_observation.is_none()
                && value.source_call.is_none()
    ) || !matches!(
        &notice.event,
        Event::AgentPromptSubmitted(value)
            if value.agent_id == identities.worker
                && !value.inference_activation
                && value.message_class == tau_proto::PromptMessageClass::Internal
                && value.submission_source == tau_proto::PromptSubmissionSource::HarnessInternal
                && value.text == super::RESTORE_NOTICE
                && value.internal_kind.is_none()
                && value.originator == tau_proto::PromptOriginator::User
                && value.display_name.as_deref() == Some(identities.worker.as_str())
                    && value.ctx_id.is_none()
    ) || !matches!(
        &prompt.event,
        Event::AgentPromptSubmitted(value)
            if value.agent_id == identities.worker
                && value.inference_activation
                && value.text == "fresh worker work"
                && value.message_class == tau_proto::PromptMessageClass::User
                && value.submission_source == tau_proto::PromptSubmissionSource::HumanUi
                && value.internal_kind.is_none()
                && value.originator == tau_proto::PromptOriginator::User
                && value.display_name.as_deref() == Some(identities.worker.as_str())
                && value.ctx_id.is_none()
    ) {
        return Err(format!("S8 worker durable pre-dispatch suffix changed: {suffix:?}").into());
    }
    let Event::AgentInferenceDispatchStarted(dispatch) = &dispatch.event else {
        return Err("S8 worker durable suffix omitted its dispatch checkpoint".into());
    };
    let Event::AgentPromptStarted(started) = &started.event else {
        return Err("S8 worker durable suffix omitted its prompt-start checkpoint".into());
    };
    let Event::ProviderResponseFinished(response) = &response_record.event else {
        return Err("S8 worker durable suffix omitted its terminal response".into());
    };
    let Event::AgentOuterTurnStarted(outer_start) = &outer_start.event else {
        return Err("S8 worker durable suffix omitted its outer-turn start".into());
    };
    let Event::AgentOuterTurnFinished(outer_finish) = &outer_finish.event else {
        return Err("S8 worker durable suffix omitted its outer-turn finish".into());
    };
    if dispatch.agent_id != identities.worker
        || started.agent_id != identities.worker
        || dispatch.agent_prompt_id != response.agent_prompt_id
        || dispatch.agent_prompt_id != started.agent_prompt_id
        || dispatch.agent_prompt_id.as_str() != format!("ap-{}-1", identities.worker.as_str())
        || dispatch.transaction_id.is_some()
        || dispatch.through != tau_proto::AgentHead::Node(tau_proto::NodeId::new(4))
        || Some(dispatch.model.to_string()).as_deref() != Some("fake/test")
        || dispatch.operation != tau_proto::PromptOperation::Inference
        || dispatch.activation_cut != tau_proto::AgentHead::Node(tau_proto::NodeId::new(3))
        || started.model.to_string() != "fake/test"
        || started.operation != tau_proto::PromptOperation::Inference
        || outer_start.agent_prompt_id != dispatch.agent_prompt_id
        || outer_start.outer_turn_id
            != tau_proto::AgentOuterTurnId::for_prompt(&dispatch.agent_prompt_id)
        || outer_finish.outer_turn_id != outer_start.outer_turn_id
        || response.agent_id != identities.worker
        || !exact_text_response(
            &response_record.event,
            &identities.worker,
            "fresh worker complete",
            true,
        )
    {
        return Err("S8 worker durable dispatch/prompt/terminal correlation changed".into());
    }
    let prompt_count = suffix
        .iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::AgentPromptSubmitted(prompt)
                    if prompt.agent_id == identities.worker
                        && prompt.text == "fresh worker work"
            )
        })
        .count();
    let response_count = suffix
        .iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_id == identities.worker
                        && finished.output_items.iter().any(|item| {
                            matches!(
                                item,
                                ContextItem::Message(message)
                                    if message.content.iter().any(|part| {
                                        matches!(
                                            part,
                                            tau_proto::ContentPart::Text { text }
                                                if text == "fresh worker complete"
                                        )
                                    })
                            )
                        })
            )
        })
        .count();
    if prompt_count != 1 || response_count != 1 {
        return Err(format!(
            "S8 worker durable suffix changed: records={}, prompt={prompt_count}, response={response_count}",
            suffix.len()
        )
        .into());
    }
    Ok(())
}

/// Validates that presentation-only Boot B activity persisted only each
/// restored agent's expected initialization replacement after clean shutdown.
pub(super) fn assert_presentation_snapshot_suffix(
    before: &DurableSessionSnapshot,
    after: &DurableSessionSnapshot,
    identities: &Identities,
) -> Result<(), Box<dyn std::error::Error>> {
    if after.session_events != before.session_events
        || after.restore_events != before.restore_events
    {
        return Err("S8 presentation resume changed membership or restore state".into());
    }
    for agent_id in identities.all() {
        let before_events = &before.agent_events[agent_id];
        let after_events = &after.agent_events[agent_id];
        let [initialization] = &after_events[before_events.len()..] else {
            return Err(format!(
                "S8 presentation resume did not append exactly one initialization replacement for {agent_id}"
            )
            .into());
        };
        if !matches!(
            &initialization.event,
            Event::AgentInitializationContextSet(context)
                if context.agent_id == *agent_id
                    && context.session_id == after.session_id
        ) {
            return Err(format!(
                "S8 presentation resume appended the wrong durable event for {agent_id}"
            )
            .into());
        }
    }
    Ok(())
}

/// Validates exact dispatch/start/prompt/finish ownership for complete outer
/// turns and returns their shared harness-runtime identity.
fn assert_lifecycle_pairs(
    records: &[PersistedAgentEvent],
    agent_id: &tau_proto::AgentId,
    session_id: &SessionId,
    expected: &[(&[&str], u64)],
) -> Result<AccountingRuntimeId, Box<dyn std::error::Error>> {
    let starts = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match &record.event {
            Event::AgentOuterTurnStarted(started) => Some((index, record, started)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let finishes = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match &record.event {
            Event::AgentOuterTurnFinished(finished) => Some((index, record, finished)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if starts.len() != expected.len() || finishes.len() != expected.len() {
        return Err(format!(
            "S8 lifecycle pair count changed for {agent_id}: starts={}, finishes={}",
            starts.len(),
            finishes.len()
        )
        .into());
    }
    let runtime_id = starts
        .first()
        .map(|(_, _, started)| started.runtime_id.clone())
        .ok_or("S8 lifecycle expectation must not be empty")?;
    if runtime_id.as_str().is_empty() {
        return Err("S8 accounting runtime identity was empty".into());
    }
    for (
        ((start_index, start_record, started), (finish_index, finish_record, finished)),
        (prompt_ids, occurrence),
    ) in starts.iter().zip(&finishes).zip(expected)
    {
        let first_prompt =
            AgentPromptId::parse(prompt_ids[0]).expect("known-safe AgentPromptId must be valid");
        let expected_turn = tau_proto::AgentOuterTurnId::for_prompt(&first_prompt);
        if start_record.source.is_some()
            || finish_record.source.is_some()
            || started.agent_id != *agent_id
            || started.session_id != *session_id
            || started.agent_prompt_id != first_prompt
            || started.outer_turn_id != expected_turn
            || started.runtime_id != runtime_id
            || started.activation
                != (AgentOuterTurnActivation::Journal {
                    occurrence: AgentHead::Node(NodeId::new(*occurrence)),
                })
            || finished.agent_id != *agent_id
            || finished.session_id != *session_id
            || finished.outer_turn_id != expected_turn
            || finished.disposition != AgentOuterTurnDisposition::Settled
            || finish_index <= start_index
        {
            return Err(format!(
                "S8 lifecycle payload changed for {agent_id}: {started:?} / {finished:?}"
            )
            .into());
        }
        for prompt_id in *prompt_ids {
            let prompt_id =
                AgentPromptId::parse(*prompt_id).expect("known-safe AgentPromptId must be valid");
            let dispatch_index = records
                .iter()
                .position(|record| {
                    matches!(
                        &record.event,
                        Event::AgentInferenceDispatchStarted(dispatch)
                            if dispatch.agent_id == *agent_id
                                && dispatch.agent_prompt_id == prompt_id
                    )
                })
                .ok_or_else(|| format!("S8 lifecycle dispatch missing for {prompt_id}"))?;
            let prompt_index = records
                .iter()
                .position(|record| {
                    matches!(
                        &record.event,
                        Event::AgentPromptStarted(prompt)
                            if prompt.agent_id == *agent_id
                                && prompt.session_id == *session_id
                                && prompt.agent_prompt_id == prompt_id
                                && prompt.outer_turn_id.as_ref() == Some(&expected_turn)
                    )
                })
                .ok_or_else(|| format!("S8 lifecycle prompt missing for {prompt_id}"))?;
            if prompt_index <= dispatch_index
                || prompt_index <= *start_index
                || prompt_index >= *finish_index
            {
                return Err(format!("S8 lifecycle ordering changed for {prompt_id}").into());
            }
        }
    }
    Ok(runtime_id)
}

/// Counts fully matched closed scenario actions in the fake-provider trace.
pub(super) fn matched_actions(fixture: &GateFixture) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(fixture
        .trace()?
        .lines()
        .filter(|line| line.contains(" matched "))
        .count())
}

/// Requires all five S8 actions and both lanes to be exactly exhausted.
pub(super) fn assert_exact_consumption(
    fixture: &GateFixture,
) -> Result<(), Box<dyn std::error::Error>> {
    let trace = fixture.trace()?;
    let matched = trace
        .lines()
        .filter(|line| line.contains(" matched "))
        .count();
    let exhausted = trace
        .lines()
        .filter(|line| line.ends_with("remaining=0"))
        .count();
    if matched != 5 || exhausted != 2 || trace.contains("mismatch") {
        return Err(format!(
            "S8 scenario consumption changed: matched={matched}, exhausted={exhausted}"
        )
        .into());
    }
    Ok(())
}

//! Strict in-process provider compaction regressions.

use std::sync::mpsc::RecvTimeoutError;

use super::*;

/// The real in-process provider/tool route must reject any unbalanced compact
/// timeline and accept the normalized post-tool threshold request. The queued
/// user prompt is steered into the same turn before compaction, and the
/// transaction's resumed inference must complete with that input.
#[test]
fn strict_provider_vertical_slice_accepts_closed_post_tool_compaction() {
    let td = TempDir::new().expect("tempdir");
    let mut h = strict_compaction_provider_harness(td.path().join("state")).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "first tool round".to_owned())
        .expect("submit first prompt");
    h.submit_user_prompt(test_session_id("s1"), "later queued prompt".to_owned())
        .expect("queue later prompt");

    let outcome = drive_to_post_compaction_terminal(&mut h);
    let shutdown = h.shutdown();
    let events = outcome.expect("drive strict post-tool continuation");
    shutdown.expect("shutdown strict fixture");
    let starts = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some((index, started)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1, "the fixture permits one post-tool pass");
    let (start_index, started) = starts[0];
    let closed_tool_result_index = events
        .iter()
        .rposition(|event| {
            matches!(
                event,
                Event::ProviderToolResult(result) | Event::ToolResult(result)
                    if result.call_id.as_str() == "call-strict-echo"
                        && result.kind == tau_proto::ToolResultKind::Final
            ) || matches!(
                event,
                Event::ProviderToolError(error) | Event::ToolError(error)
                    if error.call_id.as_str() == "call-strict-echo"
            )
        })
        .expect("closed strict tool result");
    assert!(
        closed_tool_result_index < start_index,
        "the one automatic cut follows the closed tool-result round"
    );
    assert!(
        matches!(started.cut, tau_proto::AgentHead::Node(_)) && started.resume_through.is_some(),
        "the automatic pass retains a non-root closed prefix and continuation"
    );
    assert!(
        events[..start_index].iter().any(|event| matches!(
            event, Event::AgentPromptSteered(steered)
                if steered.agent_id == started.agent_id && steered.text == "later queued prompt"
        )),
        "the queued user prompt was not steered before compaction"
    );
    let compacted_index = events
        .iter()
        .enumerate()
        .skip(start_index + 1)
        .find_map(|(index, event)| {
            matches!(
                event, Event::AgentCompacted(compacted)
                    if compacted.agent_id == started.agent_id
                        && compacted.transaction_id == started.transaction_id
                        && compacted.compact_prompt_id == started.compact_prompt_id
            )
            .then_some(index)
        })
        .expect("commit the matching standalone replacement");
    let (checkpoint_index, checkpoint) = events
        .iter()
        .enumerate()
        .skip(compacted_index + 1)
        .find_map(|(index, event)| match event {
            Event::AgentInferenceDispatchStarted(checkpoint)
                if checkpoint.agent_id == started.agent_id
                    && checkpoint.transaction_id.as_ref() == Some(&started.transaction_id) =>
            {
                Some((index, checkpoint))
            }
            _ => None,
        })
        .expect("checkpoint the continuation owned by the compaction transaction");
    assert_eq!(checkpoint.operation, tau_proto::PromptOperation::Inference);
    assert_eq!(checkpoint.activation_cut, started.cut);
    let response = events[checkpoint_index + 1..]
        .iter()
        .find_map(|event| match event {
            Event::ProviderResponseFinished(response)
                if response.agent_id == checkpoint.agent_id
                    && response.agent_prompt_id == checkpoint.agent_prompt_id =>
            {
                Some(response)
            }
            _ => None,
        })
        .expect("finish the checkpointed continuation");
    assert_eq!(response.stop_reason, tau_proto::ProviderStopReason::EndTurn);
    assert_eq!(response.error, None);
    assert!(
        response.output_items.iter().any(|item| matches!(
            item,
            ContextItem::Message(message)
                if message.role == ContextRole::Assistant
                    && message.content.iter().any(|part| matches!(
                        part,
                        ContentPart::Text { text } if text == "later prompt complete"
                    ))
        )),
        "the continuation did not complete with the steered input: {response:?}"
    );
}

/// Drives the real route until its resumed inference finishes or the strict
/// compaction rejects the request. Neither outcome requires peer disconnect.
fn drive_to_post_compaction_terminal(h: &mut Harness) -> Result<Vec<Event>, String> {
    // Leave time for the diagnostic and shutdown before nextest's 10s limit.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut served = 0;
    loop {
        h.process_runtime_deadlines();
        let events = event_log_events(h);
        if let Some(failed) = events.iter().find_map(|event| match event {
            Event::AgentStandaloneCompactionFailed(failed) => Some(failed),
            _ => None,
        }) {
            return Err(format!("strict standalone compaction failed: {failed:?}"));
        }
        let resumed = events.iter().find_map(|event| match event {
            Event::AgentInferenceDispatchStarted(checkpoint)
                if checkpoint.transaction_id.is_some() =>
            {
                Some(checkpoint)
            }
            _ => None,
        });
        if resumed.is_some_and(|checkpoint| {
            events.iter().any(|event| {
                matches!(
                    event, Event::ProviderResponseFinished(response)
                        if response.agent_id == checkpoint.agent_id
                            && response.agent_prompt_id == checkpoint.agent_prompt_id
                )
            })
        }) {
            return Ok(events);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for the post-compaction inference terminal".to_owned());
        }
        match h
            .runtime_io
            .rx
            .recv_timeout(remaining.min(Duration::from_millis(20)))
        {
            Ok(event) => {
                let event = h.expand_component_ingress_wake(event);
                h.handle_runtime_event(event, &mut served)
                    .map_err(|error| error.to_string())?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("strict fixture runtime disconnected".to_owned());
            }
        }
    }
}

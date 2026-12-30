//! Tool reconstruction and bounded-fold regressions.

use super::*;
use crate::event_renderer::EventRenderer;

/// Builds one dispatched tool start; requests that never reach this event must
/// never create reconstructed pending UI.
fn tool_started(call_id: &str) -> Event {
    Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new("fixture"),
        arguments: tau_proto::CborValue::Null,
        agent_id: "agent-1".parse().expect("valid agent id"),
        originator: tau_proto::PromptOriginator::User,
    })
}

/// Builds one canonical failed-tool terminal.
fn tool_error(call_id: &str) -> Event {
    Event::ToolError(tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new("fixture"),
        tool_type: tau_proto::ToolType::Function,
        message: "failed".to_owned(),
        details: None,
        originator: tau_proto::PromptOriginator::User,
        display: None,
    })
}

/// Builds one live progress frame retained behind the reconstructed baseline.
fn tool_progress(call_id: &str) -> Event {
    Event::ToolProgress(tau_proto::ToolProgress {
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new("fixture"),
        message: Some("working".to_owned()),
        progress: None,
        display: None,
    })
}

fn tool_output(call_id: &str) -> Event {
    Event::ToolOutputUpdated(tau_proto::ToolOutputUpdate {
        call: tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([9; 16]),
            item_index: 0,
        },
        output: tau_proto::ToolOutputReport {
            call_id: call_id.into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            sequence: 0,
            text: "replayed live fragment".to_owned(),
            omitted_bytes: 0,
        },
    })
}

/// The production subscription delivers both replayed and live previews.
/// Neither closed calls nor orphan updates can become progress blocks.
#[test]
fn subscribed_tool_output_requires_reconstructed_unfinished_owner() {
    use tau_proto::{EventSelector, HarnessInputMessage};

    let HarnessInputMessage::Subscribe(subscription) = crate::ui_client::chat_subscribe_message()
    else {
        panic!("chat subscription must produce Subscribe");
    };
    for completed in [false, true] {
        let mut stager = ColdAttachStager::staging();
        stager.admit(replay(session_started(), 1, 0));
        stager.admit(replay(agent_loaded(), 1, 1));
        stager.admit(replay(tool_call_response("stream"), 1, 2));
        assert!(
            stager
                .admit(replay(tool_started("stream"), 1, 3))
                .is_empty()
        );
        for delivery in [
            replay(tool_output("stream"), 1, 4),
            replay(tool_output("orphan"), 1, 5),
        ] {
            if subscription
                .historical_selectors
                .contains(&EventSelector::Exact(delivery.event.name()))
            {
                assert!(stager.admit(delivery).is_empty());
            }
        }
        if completed {
            stager.admit(replay(tool_error("stream"), 1, 6));
        }
        let mut update = tool_output("stream");
        let Event::ToolOutputUpdated(update_payload) = &mut update else {
            unreachable!();
        };
        update_payload.output.sequence = 1;
        if subscription
            .live_selectors
            .contains(&EventSelector::Exact(update.name()))
        {
            assert!(stager.admit(live(update, 7)).is_empty());
        }
        let ready = stager.admit(live(replay_complete(), 8));
        if completed {
            assert!(matches!(ready.as_slice(), [boundary]
                if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
        } else {
            assert!(
                matches!(ready.as_slice(), [start, historical, live, boundary]
                if matches!(&start.presentation, RendererPresentation::ReconstructedToolStart { .. })
                    && matches!(historical.event.as_ref(), Event::ToolOutputUpdated(update)
                        if update.output.call_id.as_str() == "stream" && update.output.sequence == 0)
                    && matches!(live.event.as_ref(), Event::ToolOutputUpdated(update)
                        if update.output.call_id.as_str() == "stream" && update.output.sequence == 1)
                    && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))),
                "expected a reconstructed owner, its historical and live previews, and the boundary; got {:?}",
                ready
                    .iter()
                    .map(|delivery| delivery.event.name())
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// Builds the current session identity used to scope loaded-agent replay.
fn session_started() -> Event {
    Event::SessionStarted(tau_proto::SessionStarted {
        session_id: "session-1".parse().expect("valid session id"),
        reason: tau_proto::SessionStartReason::Initial,
    })
}

/// Builds current membership for the transcript-owning fixture agent.
fn agent_loaded() -> Event {
    Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
        main: false,
        session_id: "session-1".parse().expect("valid session id"),
        agent_id: "agent-1".parse().expect("valid agent id"),
        agent_initialization_id: "fixture-init".parse().expect("valid initialization id"),
        ephemeral: false,
    })
}

/// Builds loaded membership with explicit session and agent identities.
fn agent_loaded_for(session_id: &str, agent_id: &str) -> Event {
    let mut event = agent_loaded();
    let Event::SessionAgentLoaded(loaded) = &mut event else {
        unreachable!("agent_loaded helper returns membership");
    };
    loaded.session_id = session_id.parse().expect("valid session id");
    loaded.agent_id = agent_id.parse().expect("valid agent id");
    event
}

/// Builds removal of the transcript-owning fixture agent.
fn agent_unloaded() -> Event {
    Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
        session_id: "session-1".parse().expect("valid session id"),
        agent_id: "agent-1".parse().expect("valid agent id"),
    })
}

/// Builds removal scoped to an explicit session.
fn agent_unloaded_for(session_id: &str) -> Event {
    let mut event = agent_unloaded();
    let Event::SessionAgentUnloaded(unloaded) = &mut event else {
        unreachable!("agent_unloaded helper returns membership removal");
    };
    unloaded.session_id = session_id.parse().expect("valid session id");
    event
}

/// A historical start closed before attach must not be resurrected as pending.
#[test]
fn completed_tool_is_absent_from_reconstructed_pending_rows() {
    let mut stager = ColdAttachStager::staging();
    assert!(stager.admit(replay(tool_started("done"), 1, 1)).is_empty());
    let terminal = stager.admit(replay(tool_error("done"), 1, 2));
    assert!(
        matches!(terminal.as_slice(), [delivery] if delivery.delivery_id == tau_cli_term::RendererDeliveryId::new(2))
    );

    let ready = stager.admit(live(replay_complete(), 3));

    assert!(
        matches!(ready.as_slice(), [boundary] if boundary.delivery_id == tau_cli_term::RendererDeliveryId::new(3))
    );
}

/// A dispatched start with no terminal remains pending in its original box even
/// when it produced no progress, while duplicate historical starts produce one
/// row.
#[test]
fn active_silent_tool_reconstructs_once() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 0)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 1)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 2))
            .len(),
        1
    );
    let start = replay(tool_started("active"), 1, 3);
    let start_allocation = event_allocation(start.event.as_ref());
    assert!(stager.admit(start).is_empty());
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );

    let ready = stager.admit(live(replay_complete(), 5));

    assert!(matches!(
        ready.as_slice(),
        [start, boundary]
            if matches!(start.event.as_ref(), Event::ToolStarted(started) if started.call_id.as_str() == "active")
                && event_allocation(start.event.as_ref()) == start_allocation
                && matches!(
                    &start.presentation,
                    RendererPresentation::ReconstructedToolStart { owner }
                        if owner.as_str() == "agent-1"
                )
                && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))
    ));
}

/// Historical child starts alone are not evidence of live work. A child
/// terminal uses its own parent correlation after the attach boundary.
#[test]
fn codemode_tool_terminal_after_attach_uses_its_own_parent_correlation() {
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let child = |call_id| {
        let mut event = tool_started(call_id);
        let Event::ToolStarted(started) = &mut event else {
            unreachable!()
        };
        started.parent_call_id = Some("outer".into());
        event
    };
    assert!(
        ColdAttachStager::pass_through()
            .admit(replay(child("stale"), 1, 0))
            .is_empty()
    );

    renderer.apply_setting("show-tools", "full");
    renderer.apply_setting("show-codemode-tools", "off");
    let mut stager = ColdAttachStager::staging();
    let child_terminal = |call_id| {
        let mut terminal = tool_error(call_id);
        let Event::ToolError(error) = &mut terminal else {
            unreachable!()
        };
        error.display = Some(tau_proto::ToolUseState {
            parent_call_id: Some("outer".into()),
            ..Default::default()
        });
        terminal
    };
    let started_prompt = |id: &str| {
        Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: id.parse().expect("prompt id"),
            agent_id: "agent-1".parse().expect("agent id"),
            session_id: "session-1".parse().expect("session id"),
            model: "test/model".parse().expect("model"),
            model_params: None,
            outer_turn_id: Some(tau_proto::AgentOuterTurnId::for_prompt(
                &"prompt-1".parse().expect("outer prompt"),
            )),
            operation: tau_proto::PromptOperation::Inference,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        })
    };
    let mut next_round = tool_call_response("next-outer");
    let Event::ProviderResponseFinished(response) = &mut next_round else {
        unreachable!()
    };
    response.agent_prompt_id = "prompt-2".parse().expect("prompt id");
    let mut next_child = child("next-child");
    let Event::ToolStarted(next) = &mut next_child else {
        unreachable!()
    };
    next.parent_call_id = Some("next-outer".into());

    let events = [
        replay(session_started(), 1, 1),
        replay(agent_loaded(), 1, 2),
        replay(started_prompt("prompt-1"), 1, 3),
        replay(tool_call_response("outer"), 1, 4),
        replay(child("old"), 1, 5),
        replay(child("settling"), 1, 6),
        replay(child("late"), 1, 7),
        live(replay_complete(), 8),
        live(child_terminal("settling"), 9),
        live(tool_error("outer"), 10),
        live(tool_progress("late"), 11),
        live(child_terminal("late"), 12),
        live(started_prompt("prompt-2"), 13),
        live(next_round, 14),
        live(next_child, 15),
        live(tool_error("next-child"), 16),
    ];
    for delivery in events {
        for ready in stager.admit(delivery) {
            render_delivery(&mut renderer, ready);
        }
    }
    renderer.switch_agent("agent-1".parse().expect("agent id"));
    crate::tests::sync(&handle);
    assert!(!vt.screen_contains(100, "fixture"));
    assert!(!vt.screen_contains(100, "working"));
    renderer.apply_setting("show-codemode-tools", "summarize-turn");
    crate::tests::sync(&handle);
    let text = vt.screen_text(100).join("\n");
    assert_eq!(text.matches("codemode 2/2").count(), 1, "{text}");
    assert_eq!(text.matches("codemode 1/1").count(), 1, "{text}");

    renderer.apply_setting("show-codemode-tools", "summarize-prompt");
    crate::tests::sync(&handle);
    let text = vt.screen_text(100).join("\n");
    assert_eq!(text.matches("codemode 3/3").count(), 1, "{text}");
    assert!(!text.contains("codemode 1/"), "{text}");
    renderer.apply_setting("show-codemode-tools", "full");
    crate::tests::sync(&handle);
    assert_eq!(vt.screen_text(100).join("\n").matches("fixture").count(), 3);
}

/// A live progress update followed by a terminal while attach replay is pending
/// must materialize the replayed start before both live frames. Otherwise the
/// renderer treats progress as ownerless and leaves its multiline block visible
/// after the terminal has completed the call.
#[test]
fn live_progress_then_terminal_during_attach_preserves_tool_lifecycle() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 0)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 1)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("racing"), 1, 2))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("racing"), 1, 3))
            .is_empty()
    );
    assert!(stager.admit(live(tool_progress("racing"), 4)).is_empty());
    assert!(stager.admit(live(tool_error("racing"), 5)).is_empty());
    assert!(stager.admit(live(tool_started("racing"), 6)).is_empty());

    let ready = stager.admit(live(replay_complete(), 7));

    assert!(matches!(
        ready.as_slice(),
        [start, progress, terminal, boundary]
            if matches!(start.event.as_ref(), Event::ToolStarted(started)
                if started.call_id.as_str() == "racing")
                && matches!(
                    &start.presentation,
                    RendererPresentation::ReconstructedToolStart { owner }
                        if owner.as_str() == "agent-1"
                )
                && progress.delivery_id == tau_cli_term::RendererDeliveryId::new(4)
                && terminal.delivery_id == tau_cli_term::RendererDeliveryId::new(5)
                && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))
    ));
}

/// Late progress and duplicate start reports after their terminal have no
/// active presentation owner, so attachment must discard them instead of
/// printing an unremovable progress block or recreating a settled tool row.
#[test]
fn live_lifecycle_after_terminal_during_attach_is_discarded() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 0)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 1)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("settled"), 1, 2))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("settled"), 1, 3))
            .is_empty()
    );
    assert!(stager.admit(live(tool_error("settled"), 4)).is_empty());
    assert!(stager.admit(live(tool_progress("settled"), 5)).is_empty());
    assert!(stager.admit(live(tool_started("settled"), 6)).is_empty());

    let ready = stager.admit(live(replay_complete(), 7));

    assert!(matches!(
        ready.as_slice(),
        [terminal, boundary]
            if terminal.delivery_id == tau_cli_term::RendererDeliveryId::new(4)
                && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))
    ));
}

/// Builds one provider response containing the transcript-owned tool call.
fn tool_call_response(call_id: &str) -> Event {
    Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: "prompt-1".parse().expect("valid prompt id"),
        agent_id: "agent-1".parse().expect("valid agent id"),
        output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
            call_id: call_id.into(),
            name: tau_proto::ToolName::new("test_tool"),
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
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
}

/// Builds transcript ownership for an explicit agent.
fn tool_call_response_for(call_id: &str, agent_id: &str) -> Event {
    let mut event = tool_call_response(call_id);
    let Event::ProviderResponseFinished(finished) = &mut event else {
        unreachable!("tool_call_response helper returns provider response");
    };
    finished.agent_id = agent_id.parse().expect("valid agent id");
    event
}

/// A selected tool response must flush already-held history and disable
/// staging.
#[test]
fn tool_history_keeps_protocol_order() {
    let prompt = historical_prompt("before tool");
    let tool = tool_call_response("call-1");
    let after = historical_prompt("after tool");
    let mut stager = ColdAttachStager::staging();

    assert!(stager.admit(replay(prompt.clone(), 1, 1)).is_empty());
    let tool_ready = stager.admit(replay(tool.clone(), 1, 2));
    let after_ready = stager.admit(replay(after.clone(), 1, 3));

    assert!(matches!(
        tool_ready.as_slice(),
        [held, tool_event]
            if held.event.as_ref() == &prompt
                && held.delivery_id == tau_cli_term::RendererDeliveryId::new(1)
                && tool_event.event.as_ref() == &tool
                && tool_event.delivery_id == tau_cli_term::RendererDeliveryId::new(2)
    ));
    assert!(matches!(after_ready.as_slice(), [value] if value.event.as_ref() == &after));
}

/// Tool-bearing history can end plain transcript staging before its dispatched
/// start arrives. The replay boundary must still publish that folded start.
#[test]
fn replay_boundary_drains_pending_start_after_tool_history_ends_staging() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 0)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 1)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 2))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 3))
            .is_empty()
    );

    let ready = stager.admit(live(replay_complete(), 4));

    assert!(matches!(
        ready.as_slice(),
        [start, boundary]
            if matches!(start.event.as_ref(), Event::ToolStarted(started)
                if started.call_id.as_str() == "active")
                && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))
    ));
}

/// Reconstructed starts must join both current loaded membership and a replayed
/// provider-declared tool call; an unloaded owner fails closed.
#[test]
fn replay_boundary_excludes_start_for_unloaded_agent() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("orphan"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("orphan"), 1, 4))
            .is_empty()
    );
    assert_eq!(stager.admit(replay(agent_unloaded(), 1, 5)).len(), 1);

    let ready = stager.admit(live(replay_complete(), 6));

    assert!(matches!(ready.as_slice(), [boundary]
        if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// An unload fact from another session cannot erase valid current membership.
#[test]
fn replay_boundary_ignores_unload_from_another_session() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );
    assert_eq!(
        stager
            .admit(replay(agent_unloaded_for("session-other"), 1, 5))
            .len(),
        1
    );

    let ready = stager.admit(live(replay_complete(), 6));
    assert!(matches!(ready.as_slice(), [start, boundary]
        if matches!(start.event.as_ref(), Event::ToolStarted(_))
            && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Membership from another session cannot authorize a reconstructed start.
#[test]
fn replay_boundary_excludes_agent_loaded_in_another_session() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(agent_loaded_for("session-other", "agent-1"), 1, 2))
            .len(),
        1
    );
    assert_eq!(
        stager
            .admit(replay(tool_call_response("orphan"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("orphan"), 1, 4))
            .is_empty()
    );

    let ready = stager.admit(live(replay_complete(), 5));
    assert!(matches!(ready.as_slice(), [boundary]
        if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// A start without a matching provider transcript call fails closed.
#[test]
fn replay_boundary_excludes_start_without_transcript_ownership() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert!(
        stager
            .admit(replay(tool_started("orphan"), 1, 3))
            .is_empty()
    );

    let ready = stager.admit(live(replay_complete(), 4));
    assert!(matches!(ready.as_slice(), [boundary]
        if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Transcript ownership alone cannot replace explicit current-session loaded
/// membership evidence.
#[test]
fn replay_boundary_excludes_owned_start_without_session_or_membership() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(
        stager
            .admit(replay(tool_call_response("orphan"), 1, 1))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("orphan"), 1, 2))
            .is_empty()
    );

    let ready = stager.admit(live(replay_complete(), 3));
    assert!(matches!(ready.as_slice(), [boundary]
        if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Transcript ownership by another agent cannot authorize the loaded starter;
/// its buffered progress must remain hidden while the terminal still projects.
#[test]
fn replay_boundary_excludes_unowned_start_and_buffered_progress() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(
                tool_call_response_for("orphan", "agent-other"),
                1,
                3
            ))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("orphan"), 1, 4))
            .is_empty()
    );
    assert!(stager.admit(live(tool_progress("orphan"), 5)).is_empty());
    assert!(stager.admit(live(tool_error("orphan"), 6)).is_empty());

    let ready = stager.admit(live(replay_complete(), 7));
    assert!(matches!(ready.as_slice(), [terminal, boundary]
        if terminal.delivery_id == tau_cli_term::RendererDeliveryId::new(6)
            && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// A failed replay boundary must discard buffered progress whose replay start
/// no longer has an authorized presentation owner while retaining the terminal
/// fact.
#[test]
fn replay_error_discards_reconstructed_start_and_buffered_progress() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );
    assert!(stager.admit(live(tool_progress("active"), 5)).is_empty());
    assert!(stager.admit(live(tool_error("active"), 6)).is_empty());
    let mut boundary = replay_complete();
    let Event::SessionReplayComplete(complete) = &mut boundary else {
        unreachable!("replay_complete helper returns boundary");
    };
    complete.error = Some("fixture replay failed".to_owned());

    let ready = stager.admit(live(boundary, 7));
    assert!(matches!(ready.as_slice(), [terminal, boundary]
        if terminal.delivery_id == tau_cli_term::RendererDeliveryId::new(6)
            && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// A provider error is the durable failed-call terminal and must close and
/// visibly project the replayed start instead of leaving a pending row.
#[test]
fn replayed_provider_error_closes_pending_start() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("failed"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("failed"), 1, 4))
            .is_empty()
    );

    let terminal = stager.admit(replay(
        match tool_error("failed") {
            Event::ToolError(error) => Event::ProviderToolError(error),
            _ => unreachable!("fixture returns a tool error"),
        },
        1,
        5,
    ));
    let boundary = stager.admit(live(replay_complete(), 6));

    assert!(matches!(terminal.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::ToolError(_))));
    assert!(matches!(boundary.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Every canonical UI terminal closes a fold, while the foreground background
/// placeholder deliberately keeps the call pending.
#[test]
fn canonical_tool_terminal_matrix_excludes_background_placeholder() {
    let base_result = |kind| {
        Event::ToolResultDisplay(tau_proto::ToolResultDisplay {
            call_id: "call".into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            tool_type: tau_proto::ToolType::Function,
            kind,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let terminals = [
        base_result(tau_proto::ToolResultKind::Final),
        tool_error("call"),
        Event::ToolCancelled(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "call".into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
        }),
        Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay {
            call_id: "call".into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        }),
        Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: "call".into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            tool_type: tau_proto::ToolType::Function,
            message: "failed".to_owned(),
            details: None,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        }),
    ];

    assert!(
        terminals
            .iter()
            .all(|event| tool_terminal_id(event).is_some())
    );
    assert!(
        tool_terminal_id(&base_result(
            tau_proto::ToolResultKind::BackgroundPlaceholder
        ))
        .is_none()
    );
}

/// The replay boundary closes tool buffering independently from shell snapshot
/// draining, so later live tool frames pass through immediately.
#[test]
fn live_tool_after_boundary_does_not_wait_for_shell_draining() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(shell_start(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(live(replay_complete(), 2)).len(), 1);

    let ready = stager.admit(live(tool_started("live"), 3));

    assert!(matches!(ready.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::ToolStarted(_))
            && matches!(delivery.presentation, RendererPresentation::Ordinary)));
}

/// A pre-boundary disconnect drains retained starts instead of dropping them.
#[test]
fn disconnect_drains_reconstructed_pending_start() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );

    let ready = stager.finish_before_disconnect();

    assert!(matches!(ready.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::ToolStarted(_))));
}

/// Tool reconstruction shares the byte bound and falls back to deterministic
/// baseline-then-live delivery when one additional frame would exceed it.
#[test]
fn tool_reconstruction_byte_overflow_flushes_and_stops_buffering() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    let historical_start_charge = RENDERER_QUEUE_MAX_BYTES - stager.retained_usage().bytes;
    assert!(
        stager
            .admit(replay(tool_started("active"), historical_start_charge, 4,))
            .is_empty()
    );
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::Active(_)
    ));
    assert_eq!(stager.retained_usage().bytes, RENDERER_QUEUE_MAX_BYTES);
    assert!(stager.retained_usage().items < RENDERER_QUEUE_MAX_ITEMS);

    let ready = stager.admit(live(tool_progress("active"), 5));

    assert!(matches!(
        ready.as_slice(),
        [start, progress]
            if start.delivery_id == tau_cli_term::RendererDeliveryId::new(4)
                && matches!(start.event.as_ref(), Event::ToolStarted(started)
                    if started.call_id.as_str() == "active")
                && matches!(
                    &start.presentation,
                    RendererPresentation::ReconstructedToolStart { owner }
                        if owner.as_str() == "agent-1"
                )
                && progress.delivery_id == tau_cli_term::RendererDeliveryId::new(5)
                && matches!(progress.event.as_ref(), Event::ToolProgress(progress)
                    if progress.call_id.as_str() == "active")
    ));
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::Disabled
    ));

    let later = stager.admit(live(tool_started("later"), 6));
    assert!(matches!(later.as_slice(), [start]
        if start.delivery_id == tau_cli_term::RendererDeliveryId::new(6)
            && matches!(start.event.as_ref(), Event::ToolStarted(started)
                if started.call_id.as_str() == "later")));
}

/// Pending starts and buffered live frames share the item bound; overflow emits
/// the baseline first, then every buffered/current live frame exactly once.
#[test]
fn tool_reconstruction_item_overflow_preserves_baseline_live_order() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );
    let buffered_capacity = RENDERER_QUEUE_MAX_ITEMS - stager.retained_usage().items;
    for offset in 0..buffered_capacity {
        assert!(
            stager
                .admit(live(tool_progress("active"), 5 + offset as u64))
                .is_empty()
        );
    }

    let ready = stager.admit(live(tool_progress("active"), 5 + buffered_capacity as u64));

    assert_eq!(ready.len(), buffered_capacity + 2);
    assert!(matches!(
        ready.first().map(|delivery| delivery.event.as_ref()),
        Some(Event::ToolStarted(_))
    ));
    assert!(
        ready[1..]
            .iter()
            .all(|delivery| matches!(delivery.event.as_ref(), Event::ToolProgress(_)))
    );
}

/// A late start that overflows after an already-buffered terminal must not
/// suppress the replay start needed by earlier progress or resurrect the call.
#[test]
fn item_overflow_discards_start_after_buffered_terminal() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );
    let buffered_capacity = RENDERER_QUEUE_MAX_ITEMS - stager.retained_usage().items;
    for offset in 0..buffered_capacity.saturating_sub(1) {
        assert!(
            stager
                .admit(live(tool_progress("active"), 5 + offset as u64))
                .is_empty()
        );
    }
    let terminal_id = 5 + buffered_capacity.saturating_sub(1) as u64;
    assert!(
        stager
            .admit(live(tool_error("active"), terminal_id))
            .is_empty()
    );

    let ready = stager.admit(live(tool_started("active"), terminal_id + 1));

    assert_eq!(ready.len(), buffered_capacity + 1);
    assert!(matches!(
        ready.first().map(|delivery| delivery.event.as_ref()),
        Some(Event::ToolStarted(_))
    ));
    assert!(matches!(
        ready.last().map(|delivery| delivery.event.as_ref()),
        Some(Event::ToolError(_))
    ));
    assert!(
        ready[1..ready.len().saturating_sub(1)]
            .iter()
            .all(|delivery| matches!(delivery.event.as_ref(), Event::ToolProgress(_)))
    );
}

/// Duplicate live terminals must project only the first visible outcome after
/// the reconstructed start and progress have completed the tool lifecycle.
#[test]
fn duplicate_terminal_during_attach_is_discarded() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );
    assert!(stager.admit(live(tool_progress("active"), 5)).is_empty());
    assert!(stager.admit(live(tool_error("active"), 6)).is_empty());
    assert!(stager.admit(live(tool_error("active"), 7)).is_empty());

    let ready = stager.admit(live(replay_complete(), 8));

    assert!(matches!(
        ready.as_slice(),
        [start, progress, terminal, boundary]
            if matches!(start.event.as_ref(), Event::ToolStarted(_))
                && progress.delivery_id == tau_cli_term::RendererDeliveryId::new(5)
                && terminal.delivery_id == tau_cli_term::RendererDeliveryId::new(6)
                && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))
    ));
}

/// Historical overflow suppresses every replayed start until the boundary
/// instead of exposing a partial, unowned, completed, or unloaded baseline.
#[test]
fn historical_tool_overflow_fails_closed_until_replay_boundary() {
    let mut stager = ColdAttachStager::staging();
    for index in 0..=RENDERER_QUEUE_MAX_ITEMS {
        assert!(
            stager
                .admit(replay(
                    tool_started(&format!("call-{index}")),
                    1,
                    index as u64
                ))
                .is_empty()
        );
    }
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::FailedClosed
    ));

    let terminal = stager.admit(replay(tool_error("call-0"), 1, 2_000));
    assert!(matches!(terminal.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::ToolError(_))));
    assert_eq!(
        stager
            .admit(replay(tool_call_response("call-late"), 1, 2_001))
            .len(),
        1
    );
    assert_eq!(stager.admit(replay(agent_unloaded(), 1, 2_002)).len(), 1);
    assert!(
        stager
            .admit(replay(tool_started("call-late"), 1, 2_003))
            .is_empty()
    );

    let boundary = stager.admit(live(replay_complete(), 2_004));
    assert!(matches!(boundary.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Replacing a start must fit at either cap, but a terminal whose net charge
/// really exceeds the byte cap still invalidates the reconstructed baseline.
#[test]
fn replay_terminal_replacement_uses_net_retained_capacity() {
    for (fill_items, overflows) in [(true, false), (false, false), (false, true)] {
        let mut stager = ColdAttachStager::staging();
        stager.admit(replay(session_started(), 1, 0));
        stager.admit(replay(agent_loaded(), 1, 1));
        stager.admit(replay(tool_call_response("active"), 1, 2));
        stager.admit(replay(tool_started("active"), 1, 3));

        let start_charge = if fill_items {
            let remaining = RENDERER_QUEUE_MAX_ITEMS - stager.retained_usage().items;
            for index in 1..remaining {
                stager.admit(replay(
                    tool_started(&format!("unowned-{index}")),
                    1,
                    (4 + index) as u64,
                ));
            }
            1
        } else {
            RENDERER_QUEUE_MAX_BYTES - stager.retained_usage().bytes
        };
        stager.admit(replay(tool_started("closing"), start_charge, 2_000));
        let filled = stager.retained_usage();
        if fill_items {
            assert_eq!(filled.items, RENDERER_QUEUE_MAX_ITEMS);
        } else {
            assert_eq!(filled.bytes, RENDERER_QUEUE_MAX_BYTES);
        }

        // The settled index additionally charges the replay owner's identity.
        let terminal_bytes = if fill_items {
            1
        } else {
            start_charge - "agent-1".len() + usize::from(overflows)
        };
        let terminal = stager.admit(replay(tool_error("closing"), terminal_bytes, 2_001));
        assert!(matches!(terminal.as_slice(), [delivery]
            if matches!(delivery.event.as_ref(), Event::ToolError(error)
                if error.call_id.as_str() == "closing")));

        let ready = stager.admit(live(replay_complete(), 2_002));
        if overflows {
            assert!(matches!(ready.as_slice(), [boundary]
                if matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
        } else {
            assert!(
                matches!(ready.as_slice(), [start, boundary]
                if matches!(&start.presentation, RendererPresentation::ReconstructedToolStart { .. })
                    && matches!(start.event.as_ref(), Event::ToolStarted(start)
                        if start.call_id.as_str() == "active")
                    && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))),
                "replacement at the {} cap lost the unrelated running call",
                if fill_items { "item" } else { "byte" }
            );
        }
    }
}

/// Completed-call previews are released at each terminal rather than charging
/// the full history against the still-running owner's replay budget.
#[test]
fn settled_replay_previews_do_not_exhaust_running_tool_budget() {
    let mut stager = ColdAttachStager::staging();
    stager.admit(replay(session_started(), 1, 0));
    stager.admit(replay(agent_loaded(), 1, 1));
    stager.admit(replay(tool_call_response("active"), 1, 2));
    stager.admit(replay(tool_started("active"), 1, 3));
    assert!(stager.admit(replay(tool_output("active"), 1, 4)).is_empty());
    let mut delivery_id = 5;
    // One call's bounded preview stream fits comfortably. Only the sum of
    // previews from many completed calls would exceed the staging bound.
    const UPDATES_PER_CALL: usize = 64;
    for index in 0..=(RENDERER_QUEUE_MAX_ITEMS / UPDATES_PER_CALL) {
        let call_id = format!("completed-{index}");
        stager.admit(replay(tool_call_response(&call_id), 1, delivery_id));
        stager.admit(replay(tool_started(&call_id), 1, delivery_id + 1));
        delivery_id += 2;
        for sequence in 0..UPDATES_PER_CALL {
            let Event::ToolOutputUpdated(mut update) = tool_output(&call_id) else {
                unreachable!();
            };
            update.output.sequence = sequence as u64;
            stager.admit(replay(Event::ToolOutputUpdated(update), 1, delivery_id));
            delivery_id += 1;
        }
        stager.admit(replay(tool_error(&call_id), 1, delivery_id));
        delivery_id += 1;
    }
    let ready = stager.admit(live(replay_complete(), delivery_id));
    assert!(matches!(ready.as_slice(), [start, output, boundary]
        if matches!(&start.presentation, RendererPresentation::ReconstructedToolStart { .. })
            && matches!(start.event.as_ref(), Event::ToolStarted(start)
                if start.call_id.as_str() == "active")
            && matches!(output.event.as_ref(), Event::ToolOutputUpdated(update)
                if update.output.call_id.as_str() == "active")
            && matches!(boundary.event.as_ref(), Event::SessionReplayComplete(_))));
}

/// Reconstruction indexes share the item bound, are consumed at the boundary,
/// and cannot regrow from post-boundary provider traffic.
#[test]
fn ownership_metadata_is_bounded_and_cleared_at_boundary() {
    let mut stager = ColdAttachStager::staging();
    for index in 0..=RENDERER_QUEUE_MAX_ITEMS {
        assert_eq!(
            stager
                .admit(replay(
                    tool_call_response(&format!("call-{index}")),
                    1,
                    index as u64
                ))
                .len(),
            1
        );
    }
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::FailedClosed
    ));
    assert_eq!(stager.admit(live(replay_complete(), 2_000)).len(), 1);
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::Disabled
    ));

    for index in 0..RENDERER_QUEUE_MAX_ITEMS {
        assert_eq!(
            stager
                .admit(replay(
                    tool_call_response(&format!("post-{index}")),
                    RENDERER_QUEUE_MAX_BYTES,
                    3_000 + index as u64
                ))
                .len(),
            1
        );
    }
    assert_eq!(stager.retained_usage(), RetainedUsage::default());
}

/// A live scope update that cannot fit invalidates the historical baseline
/// rather than authorizing it from stale pre-update membership.
#[test]
fn live_scope_metadata_overflow_discards_stale_pending_baseline() {
    let mut stager = ColdAttachStager::staging();
    assert_eq!(stager.admit(replay(session_started(), 1, 1)).len(), 1);
    assert_eq!(stager.admit(replay(agent_loaded(), 1, 2)).len(), 1);
    assert_eq!(
        stager
            .admit(replay(tool_call_response("active"), 1, 3))
            .len(),
        1
    );
    assert!(
        stager
            .admit(replay(tool_started("active"), 1, 4))
            .is_empty()
    );

    let mut replacement = live(agent_loaded_for("session-other", "agent-1"), 5);
    replacement.queue_bytes = RENDERER_QUEUE_MAX_BYTES;
    let ready = stager.admit(replacement);
    assert!(matches!(ready.as_slice(), [membership]
        if matches!(membership.event.as_ref(), Event::SessionAgentLoaded(_))));
    assert!(matches!(
        stager.tool_reconciliation,
        ToolReconciliation::FailedClosed
    ));

    let boundary = stager.admit(live(replay_complete(), 6));
    assert!(matches!(boundary.as_slice(), [delivery]
        if matches!(delivery.event.as_ref(), Event::SessionReplayComplete(_))));
}

fn journal(owner: &str, completed: bool) -> Vec<Event> {
    let mut declaration = tool_call_response_for("shared", owner);
    let Event::ProviderResponseFinished(response) = &mut declaration else {
        unreachable!()
    };
    response.agent_prompt_id = format!("prompt-{owner}").parse().expect("prompt");
    let mut events = vec![agent_started(owner), declaration];
    if completed {
        let Event::ToolError(mut error) = tool_error("shared") else {
            unreachable!()
        };
        error.message = format!("failed-{owner}");
        events.push(tool_output("shared"));
        events.push(Event::ProviderToolError(error));
    }
    events
}

#[test]
fn reload_during_live_tool_preserves_running_owner() {
    check_running_owner(None);
}

#[test]
fn reload_cold_attach_reconstructs_running_owner_in_either_order() {
    for main_first in [true, false] {
        check_running_owner(Some(main_first));
    }
}

fn check_running_owner(cold_main_first: Option<bool>) {
    let (_term, handle, vt) = crate::tests::setup(120, 32);
    let mut renderer = crate::tests::marker_test_renderer(handle.clone());
    let main = tau_proto::AgentId::parse("main").expect("agent");
    let worker = tau_proto::AgentId::parse("worker").expect("agent");
    let mut stager = ColdAttachStager::staging();
    let mut events = vec![replay(session_started(), 1, 0)];
    for owner in ["main", "worker"] {
        events.push(replay(
            agent_loaded_for("session-1", owner),
            1,
            events.len() as u64,
        ));
    }
    if cold_main_first.is_none() {
        events.push(live(replay_complete(), 3));
    }
    // Starts live in the session restore prelude, not the agent journals.
    let start_for = |owner: &str| {
        let Event::ToolStarted(mut start) = tool_started("shared") else {
            unreachable!()
        };
        start.agent_id = owner.parse().expect("agent");
        Event::ToolStarted(start)
    };
    if cold_main_first.is_some() {
        events.push(replay(start_for("worker"), 1, 3));
        events.push(replay(start_for("main"), 1, 4));
    }
    let mut owners = ["main", "worker"];
    if cold_main_first == Some(false) {
        owners.reverse();
    }
    for owner in owners {
        for event in journal(owner, owner == "worker") {
            let id = events.len() as u64;
            let mut delivery = replay(event, 1, id);
            if cold_main_first.is_none() {
                if owner == "main" {
                    delivery.replay = false;
                } else {
                    delivery.presentation = RendererPresentation::Replay;
                }
            }
            events.push(delivery);
        }
        if owner == "main" && cold_main_first.is_none() {
            events.push(live(start_for(owner), events.len() as u64));
        }
    }
    if cold_main_first.is_some() {
        events.push(live(replay_complete(), 20));
    }
    let mut reconstructed = Vec::new();
    for delivery in events
        .into_iter()
        .flat_map(|delivery| stager.admit(delivery))
    {
        if let RendererPresentation::ReconstructedToolStart { owner } = &delivery.presentation {
            reconstructed.push(owner.clone());
        }
        if cold_main_first.is_some() {
            assert!(
                !matches!(*delivery.event, Event::ToolOutputUpdated(_)),
                "closed journal output must not attach to main"
            );
        }
        render_delivery(&mut renderer, delivery);
    }
    if cold_main_first.is_some() {
        assert_eq!(reconstructed, std::slice::from_ref(&main));
    }
    renderer.switch_agent(worker.clone());
    assert_eq!(renderer.test_active_tool_count(), 0);
    let progress = tool_progress("shared");
    assert_eq!(
        renderer.agent_id_for_event_for_test(&progress),
        Some(main.clone())
    );
    renderer.handle(&progress);
    renderer.switch_agent(main.clone());
    assert_eq!(renderer.test_active_tool_count(), 1);
    renderer.switch_agent(worker);
    renderer.handle(&tool_error("shared"));
    crate::tests::sync(&handle);
    let text = vt.screen_text(120).join("\n");
    assert_eq!(text.matches("failed-worker").count(), 1, "{text}");
    renderer.switch_agent(main);
    assert_eq!(renderer.test_active_tool_count(), 0);
    crate::tests::sync(&handle);
    let text = vt.screen_text(120).join("\n");
    assert!(
        text.contains("failed") && !text.contains("failed-worker"),
        "{text}"
    );
}

#[test]
fn reload_completed_journals_retain_one_terminal_each_in_either_order() {
    use crate::chat::replay_occurrences::ReplayOccurrences;
    for order in [["main", "worker"], ["worker", "main"]] {
        let (_term, handle, vt) = crate::tests::setup(120, 32);
        let mut renderer = crate::tests::marker_test_renderer(handle.clone());
        let mut occurrences = ReplayOccurrences::default();
        let mut stager = ColdAttachStager::pass_through();
        for delivery in stager.admit(live(replay_complete(), 0)) {
            render_delivery(&mut renderer, delivery);
        }
        for owner in order.into_iter().chain(order) {
            for (index, event) in journal(owner, true).into_iter().enumerate() {
                let mut wire = tau_proto::EventDelivery::replay(UnixMicros::new(1), event);
                let id = if owner == "main" { 1 } else { 10 } + index as u8;
                wire.agent_observation = Some(tau_proto::ObservationId::from_bytes([id; 16]));
                if occurrences.admit(&wire) {
                    let delivery =
                        renderer_event_from_delivery(wire, 1, RendererDeliveryId::new(id.into()))
                            .expect("renderer event");
                    for ready in stager.admit(delivery) {
                        render_delivery(&mut renderer, ready);
                    }
                }
            }
        }
        for owner in order {
            renderer.switch_agent(owner.parse().expect("agent"));
            crate::tests::sync(&handle);
            let text = vt.screen_text(120).join("\n");
            assert_eq!(text.matches("failed-").count(), 1, "{text}");
            assert!(text.contains(&format!("failed-{owner}")), "{text}");
        }
    }
}

#[test]
fn reload_rejection_retains_owner_until_error_across_replay_cut() {
    for replay_rejection in [true, false] {
        let (_term, handle, vt) = crate::tests::setup(120, 32);
        let mut renderer = crate::tests::marker_test_renderer(handle.clone());
        renderer.switch_agent("main".parse().expect("agent"));
        let mut stager = ColdAttachStager::staging();
        let rejection = Event::ToolRejected(tau_proto::ToolRejected {
            call_id: "shared".into(),
            tool_name: tau_proto::ToolName::new("fixture"),
            tool_type: tau_proto::ToolType::Function,
            message: "rejected".to_owned(),
            originator: tau_proto::PromptOriginator::User,
        });
        let (first, second, third) = if replay_rejection {
            (
                replay(rejection, 1, 3),
                live(replay_complete(), 4),
                live(tool_error("shared"), 5),
            )
        } else {
            (
                live(rejection, 3),
                live(tool_error("shared"), 4),
                live(replay_complete(), 5),
            )
        };
        for delivery in [
            replay(agent_started("worker"), 1, 1),
            replay(tool_call_response_for("shared", "worker"), 1, 2),
            first,
            second,
            third,
        ] {
            for ready in stager.admit(delivery) {
                render_delivery(&mut renderer, ready);
            }
        }
        crate::tests::sync(&handle);
        assert!(!vt.screen_contains(120, "failed"));
        renderer.switch_agent("worker".parse().expect("worker"));
        crate::tests::sync(&handle);
        assert_eq!(vt.screen_text(120).join("\n").matches("failed").count(), 1);
    }
}

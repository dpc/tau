//! Prompt routing and stream privacy across the replay/live boundary.

use super::*;

fn attach(renderer: &mut EventRenderer, history: &[Event]) {
    for (index, event) in history.iter().enumerate() {
        renderer.handle_cold_attach_replay_socket_delivery(
            event,
            tau_proto::UnixMicros::new(index as u64 + 1),
            tau_cli_term::RendererDeliveryId::new(index as u64 + 1),
        );
    }
    renderer.handle_attach_agent_selection_socket_delivery(
        &Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
            main_agent_id: Some(agent_id("main")),
            session_id: test_session_id("s1"),
            error: None,
        }),
        &agent_id("main"),
        tau_proto::UnixMicros::new(10),
        tau_cli_term::RendererDeliveryId::new(10),
    );
}

fn receipt() -> Event {
    Event::ProviderPromptSubmitted(tau_proto::ProviderPromptSubmitted {
        agent_prompt_id: test_agent_prompt_id("ap-replay"),
        originator: tau_proto::PromptOriginator::User,
    })
}

fn attach_during_compaction(renderer: &mut EventRenderer) {
    attach(
        renderer,
        &[
            Event::AgentStandaloneCompactionStarted(standalone_compaction_started(
                "ct-replay",
                "ap-replay",
            )),
            Event::AgentPromptStarted(standalone_compaction_prompt_started("ap-replay")),
        ],
    );
    assert!(!renderer.main_agent_turn_active_for_test());
    assert!(!renderer.agent_has_active_prompt_for_test(&agent_id("main")));
}

/// Neither a local-summary sample nor native progress opens an ordinary
/// response.
#[test]
fn replayed_compaction_start_keeps_live_samples_private() {
    let started = standalone_compaction_started("ct-replay", "ap-replay");
    for (progress, terminal, expected) in [
        (
            true,
            Event::AgentCompacted(AgentCompacted {
                effectiveness: None,
                compaction_input_bytes: None,
                original_input_tokens: None,
                compaction_output_tokens: None,
                agent_id: started.agent_id.clone(),
                transaction_id: started.transaction_id.clone(),
                cut: tau_proto::AgentHead::Root,
                suffix_end: tau_proto::AgentHead::Root,
                compact_prompt_id: started.compact_prompt_id,
                model: started.model,
                operation: started.operation,
                replacement_window: Vec::new(),
            }),
            "ok 2/2",
        ),
        (
            false,
            Event::AgentStandaloneCompactionFailed(AgentStandaloneCompactionFailed {
                agent_id: started.agent_id,
                transaction_id: started.transaction_id,
                cut: tau_proto::AgentHead::Root,
                reason: tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded,
                resume_through: None,
                context_retreat: None,
                output_length_continuation: None,
                error_category: None,
                incomplete_response: None,
            }),
            "Summary output-token limit reached.",
        ),
    ] {
        let (_term, handle, vt) = setup(120, 24);
        let mut renderer = marker_test_renderer(handle.clone());
        attach_during_compaction(&mut renderer);
        sync(&handle);
        assert!(!vt.screen_contains(120, "compact "));
        renderer.handle(&receipt());
        sync(&handle);
        assert!(!vt.screen_contains(120, "◇ …"));

        let mut sample = main_provider_response_stats_update("ap-replay", 4096, 0);
        if progress {
            sample.compaction = Some(tau_proto::ProviderResponseCompactionUpdate {
                status: tau_proto::ProviderResponseCompactionStatus::Started,
                current: Some(2),
                total: None,
                original_input_tokens: None,
                compaction_output_tokens: None,
            });
        }
        renderer.handle(&Event::ProviderResponseUpdated(sample));
        sync(&handle);
        assert!(!vt.screen_contains(120, "◇ …"));
        assert_eq!(vt.screen_contains(120, "compact 2/?"), progress);
        assert!(!vt.screen_contains(120, "2/2"));
        renderer.handle(&terminal);
        sync(&handle);
        assert!(
            vt.screen_contains(120, expected),
            "{:?}",
            vt.screen_text(120)
        );
        assert!(!vt.screen_contains(120, "compact 2/?"));
        assert!(!vt.screen_contains(120, "◇ …"));
        assert!(!renderer.agent_has_active_prompt_for_test(&agent_id("main")));
        assert!(!renderer.main_agent_turn_active_for_test());
    }
}

/// Defend against custom provider deltas and an unexpected ordinary final.
#[test]
fn replayed_compaction_start_suppresses_private_text() {
    let (_term, handle, vt) = setup(100, 24);
    let mut renderer = marker_test_renderer(handle.clone());
    attach_during_compaction(&mut renderer);
    for event in [
        Event::ProviderResponseUpdated(provider_response_delta_update(
            test_agent_prompt_id("ap-replay"),
            "private answer",
            Some("private reasoning".to_owned()),
            tau_proto::PromptOriginator::User,
        )),
        Event::ProviderResponseFinished(finished_response(
            "ap-replay",
            vec![assistant_message_item("private final")],
        )),
    ] {
        renderer.handle(&event);
        sync(&handle);
        assert!(!vt.screen_contains(100, "private"));
        let editor = renderer.editor_context();
        let editor = editor.lock().expect("editor");
        assert!(editor.current_response.is_none() && editor.last_response.is_none());
    }
}

#[test]
fn replayed_worker_start_routes_live_receipt_before_first_update() {
    let (_term, handle, vt) = setup(100, 24);
    let mut renderer = marker_test_renderer(handle.clone());
    let mut start = agent_prompt_started("ap-replay", "s1");
    start.agent_id = agent_id("worker");
    attach(&mut renderer, &[Event::AgentPromptStarted(start)]);
    renderer.handle(&receipt());
    sync(&handle);
    assert!(!vt.screen_contains(100, "◇ …"));
    renderer.switch_agent(agent_id("worker"));
    sync(&handle);
    assert!(vt.screen_contains(100, "◇ …"));
}

#[test]
fn unmapped_worker_termination_preserves_selected_editor_response() {
    let (_term, handle, _vt) = setup(100, 24);
    let mut renderer = marker_test_renderer(handle);
    renderer.switch_agent(agent_id("main"));
    renderer.handle(&Event::AgentPromptStarted(agent_prompt_started(
        "ap-main", "s1",
    )));
    renderer.handle(&Event::ProviderResponseUpdated(
        provider_response_delta_update(
            test_agent_prompt_id("ap-main"),
            "main answer",
            None,
            tau_proto::PromptOriginator::User,
        ),
    ));
    renderer.handle(&Event::AgentPromptTerminated(AgentPromptTerminated {
        automatic_compaction_decision: None,
        agent_id: agent_id("worker"),
        agent_prompt_id: test_agent_prompt_id("ap-worker"),
        reason: AgentPromptTerminationReason::Canceled,
        originator: tau_proto::PromptOriginator::User,
    }));
    assert_eq!(
        renderer
            .editor_context()
            .lock()
            .expect("editor")
            .current_response
            .as_deref(),
        Some("main answer")
    );
}

#[test]
fn live_prompt_start_during_cold_attach_activates_prompt() {
    let (_term, handle, _vt) = setup(100, 24);
    let mut renderer = marker_test_renderer(handle);
    renderer.switch_agent(agent_id("main"));
    renderer.handle_cold_attach_socket_delivery(
        &Event::AgentPromptStarted(agent_prompt_started("ap-live", "s1")),
        tau_proto::UnixMicros::new(1),
        tau_cli_term::RendererDeliveryId::new(1),
        false,
    );
    assert!(renderer.agent_has_active_prompt_for_test(&agent_id("main")));
}

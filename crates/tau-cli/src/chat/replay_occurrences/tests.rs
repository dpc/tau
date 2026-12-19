use super::*;

#[test]
fn reload_replays_only_missing_occurrences_and_current_snapshots() {
    use tau_proto::{AgentId, AgentUserInteractionRecorded, UnixMicros};
    let event = Event::AgentUserInteractionRecorded(AgentUserInteractionRecorded {
        agent_id: AgentId::parse("worker").expect("agent id"),
    });
    let mut attachment = ReplayOccurrences::default();
    let mut delivery = EventDelivery::live(UnixMicros::new(1), event);
    delivery.agent_observation = Some(ObservationId::from_bytes([1; 16]));
    assert!(attachment.admit(&delivery));
    delivery.replay = true;
    assert!(!attachment.admit(&delivery));
    // Same body and timestamp, different occurrence while the agent was away.
    delivery.agent_observation = Some(ObservationId::from_bytes([2; 16]));
    assert!(attachment.admit(&delivery));
    assert!(!attachment.admit(&delivery));
    assert!(ReplayOccurrences::default().admit(&delivery));
    delivery.agent_observation = None;
    assert!(attachment.admit(&delivery));
    assert!(attachment.admit(&delivery));
}

#[test]
fn reload_correlates_live_tool_error_with_canonical_failure() {
    let error = tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "historical-call".into(),
        tool_name: tau_proto::ToolName::new("fixture"),
        tool_type: tau_proto::ToolType::Function,
        message: "historical failure".to_owned(),
        details: None,
        originator: tau_proto::PromptOriginator::User,
        display: None,
    };
    let mut attachment = ReplayOccurrences::default();
    let mut live = EventDelivery::direct(Event::ToolError(error.clone()));
    assert!(attachment.admit(&live));
    let mut replay = EventDelivery::replay(
        tau_proto::UnixMicros::new(2),
        Event::ProviderToolError(error),
    );
    replay.agent_observation = Some(ObservationId::from_bytes([3; 16]));
    assert!(
        attachment.admit(&replay),
        "runtime-only errors have no replay partner"
    );
    let mut attachment = ReplayOccurrences::default();
    live.agent_observation = replay.agent_observation;
    assert!(attachment.admit(&live));
    assert!(!attachment.admit(&replay));
    replay.agent_observation = Some(ObservationId::from_bytes([4; 16]));
    assert!(attachment.admit(&replay), "same call ID, different journal");
    live.agent_observation = replay.agent_observation;
    assert!(!attachment.admit(&live), "delayed live error after replay");
    assert!(ReplayOccurrences::default().admit(&replay));
}

#[test]
fn reload_keeps_distinct_background_phases_across_journals() {
    let mut attachment = ReplayOccurrences::default();
    for id in [1, 3] {
        for (offset, event) in [
            Event::ToolResultDisplay(tau_proto::ToolResultDisplay {
                call_id: "shared".into(),
                tool_name: tau_proto::ToolName::new("fixture"),
                tool_type: tau_proto::ToolType::Function,
                originator: Default::default(),
                display: None,
                kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
            }),
            Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay {
                call_id: "shared".into(),
                tool_name: tau_proto::ToolName::new("fixture"),
                tool_type: tau_proto::ToolType::Function,
                originator: Default::default(),
                display: None,
            }),
        ]
        .into_iter()
        .enumerate()
        {
            let mut delivery = EventDelivery::direct(event);
            delivery.replay = id == 3;
            delivery.agent_observation = Some(ObservationId::from_bytes([id + offset as u8; 16]));
            assert!(attachment.admit(&delivery));
            delivery.replay = true;
            assert!(!attachment.admit(&delivery));
            delivery.replay = false;
            assert!(!attachment.admit(&delivery), "late display after replay");
        }
    }
}

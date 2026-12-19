//! Exercise the directed response and ensure rejected input cannot publish a
//! stop.
use super::*;

pub(super) fn reject(h: &mut Harness, cid: &AgentId, stale: AgentPromptId, expected: &str) {
    let (ui, mut reader) = lifecycle::connect_socket_ui(h);
    let before = h.runtime_io.event_log.next_seq();
    h.handle_cancel_prompt(
        &ui,
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            agent_prompt_id: Some(stale),
        },
    );
    assert_eq!(lifecycle::read_notice(&mut reader).message, expected);
    assert_eq!(h.runtime_io.event_log.next_seq(), before);
    assert!(
        h.agent_runtime.agent_registry.agents[cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
}

pub(super) fn reject_stale(h: &mut Harness, cid: &AgentId, stale: AgentPromptId) {
    reject(h, cid, stale, "cancel request targets a different prompt");
}

//! Observe the actual live delivery envelope, not the persisted prompt fact.

use super::*;

pub(super) struct PromptStartObserver(Arc<Mutex<Vec<RoutedFrame>>>);

impl PromptStartObserver {
    pub(super) fn connect(h: &mut Harness) -> Self {
        let id = "prompt-start-observer";
        let frames = connect_test_client(h, id, tau_proto::ClientKind::Ui);
        h.runtime_io
            .bus
            .set_subscriptions(
                &crate::test_connection_id(id),
                Vec::new(),
                vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_PROMPT_STARTED,
                )],
            )
            .expect("subscribe to live starts");
        Self(frames)
    }

    pub(super) fn assert_start(&self, prompt: &AgentPromptId, fresh: bool) {
        let frames = self.0.lock().expect("observer");
        let deliveries: Vec<_> = frames.iter().filter_map(|frame| frame.frame.as_delivery())
            .filter(|delivery| !delivery.replay && matches!(delivery.event(), Event::AgentPromptStarted(started) if &started.agent_prompt_id == prompt))
            .map(|delivery| delivery.prompt_trigger_fresh).collect();
        assert_eq!(deliveries, [Some(fresh)], "live prompt {prompt}");
    }
}

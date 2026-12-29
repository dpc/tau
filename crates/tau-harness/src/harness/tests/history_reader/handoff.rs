//! Follow a cold subscription through real shared egress, not a synchronous
//! sink. The harness installs selectors and queues replay in one turn. Delay
//! only the follower release to explore live admissions behind that boundary.

use std::cell::Cell;
use std::rc::Rc;

use tau_core::SharedDeliveryTarget;

use super::*;
use crate::event::{ChannelSink, WriterCommand};

struct HeldRelease {
    /// Real shared destination and its retention owner.
    sink: ChannelSink,
    log: Arc<crate::event_log::EventLog>,
    /// Set on replay begin and cleared only by the test's explicit release.
    held: bool,
    /// Observe the request to resume, including its order relative to replay.
    finished: Rc<Cell<Option<usize>>>,
}

impl ConnectionSink for HeldRelease {
    fn send(&mut self, frame: RoutedFrame) -> Result<(), ConnectionSendError> {
        self.sink.send(frame)
    }

    fn shared_delivery_target(&self) -> Option<SharedDeliveryTarget> {
        self.sink.shared_delivery_target()
    }

    fn send_shared(
        &mut self,
        frame: RoutedFrame,
        targets: &[SharedDeliveryTarget],
    ) -> Result<Vec<SharedDeliveryTarget>, ConnectionSendError> {
        self.sink.send_shared(frame, targets)
    }

    fn begin_catch_up(&mut self) {
        self.held = true;
        self.sink.begin_catch_up();
    }

    fn finish_catch_up(&mut self) {
        if self.held && self.finished.get().is_none() {
            let consumer = self.shared_delivery_target().expect("shared").consumer();
            let (paused, owed) = self.log.follower_for_test(consumer).expect("connected");
            assert!(paused);
            self.finished.set(Some(owed));
            return;
        }
        self.held = false;
        self.sink.finish_catch_up();
    }

    fn retire(&mut self) {
        self.sink.retire();
    }
}

#[test]
fn bounded_cold_handoff() {
    for replace in [false, true] {
        for disconnect in [false, true] {
            exercise(replace, disconnect);
        }
    }
}

fn exercise(replace: bool, disconnect: bool) {
    let root = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(root.path()).expect("harness");
    let agent = cold_agent(&mut h);
    let log = h.runtime_io.event_log.clone();
    let (tx, rx) = mpsc::channel();
    let id = crate::test_connection_id("history-ui");
    let sink =
        ChannelSink::new(&tx, log.clone(), h.runtime_io.tx.clone(), id.clone()).expect("channel");
    let WriterCommand::Follow { consumer, .. } = rx.recv().expect("writer");
    let finished = Rc::new(Cell::new(None));
    h.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(id.clone()),
            name: crate::test_extension_name("history-ui"),
            kind: tau_proto::ClientKind::Ui,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(HeldRelease {
            sink,
            log: log.clone(),
            held: false,
            finished: finished.clone(),
        }),
    ));

    let mut live = if replace {
        h.complete_subscription(&id, Vec::new(), selectors())
            .expect("old live");
        Vec::new()
    } else {
        selectors()
    };
    live.push(EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT));
    h.publish_event(None, draft_event("early"));
    let cut = ReadCut::install(&mut h);
    h.complete_subscription(&id, selectors(), live)
        .expect("defer");
    cut.wait();
    h.publish_event(None, metadata(&agent, "during"));
    h.publish_event(None, draft_event("reading"));
    let old = if replace { 3 } else { 0 }; // Both initial markers and live metadata.
    assert_eq!(log.follower_for_test(consumer), Some((false, old)));
    assert_eq!(finished.get(), None);
    if disconnect {
        h.handle_disconnect(&id);
    }
    cut.finish(&mut h);
    assert!(h.runtime_io.publication.pending_error.is_none());
    if disconnect {
        assert_eq!(finished.get(), None);
        assert_eq!(log.follower_for_test(consumer), None);
        assert!(
            h.session_runtime
                .agent_store
                .agent_history_is_evicted(&agent)
        );
        return;
    }
    // Three replay deliveries and both completion markers precede release.
    assert_eq!(finished.get(), Some(old + 5));
    h.publish_event(None, metadata(&agent, "paused"));
    h.publish_event(None, draft_event("paused"));
    let owed = old + 5 + if replace { 1 } else { 2 };
    assert_eq!(log.follower_for_test(consumer), Some((true, owed)));
    h.runtime_io.bus.finish_catch_up(&id).expect("release");
    assert_eq!(log.follower_for_test(consumer), Some((false, owed)));
    h.publish_event(None, metadata(&agent, "after"));
    h.publish_event(None, draft_event("after"));

    // Capture a finite tail even if the implementation missed a delivery.
    log.close_consumer_after_current(consumer);
    let mut observed = Vec::new();
    while let Some(pending) = log.next_egress(consumer) {
        if let HarnessOutputMessage::Deliver(delivery) = pending.frame() {
            let value = match peel_inner_event(pending.frame()).expect("event") {
                Event::AgentMetadataSet(set) => {
                    let CborValue::Text(text) = &set.value else {
                        panic!("metadata")
                    };
                    format!("metadata:{text}")
                }
                Event::UiPromptDraft(draft) => {
                    format!("draft:{}", draft.text.as_deref().expect("text"))
                }
                Event::AgentReplayComplete(end) => {
                    assert_eq!(end.agent_id, agent);
                    assert!(end.error.is_none());
                    "agent".to_owned()
                }
                Event::SessionReplayComplete(end) => {
                    assert!(end.error.is_none());
                    "session".to_owned()
                }
                other => panic!("unexpected {other:?}"),
            };
            observed.push((value, delivery.replay));
        }
        log.acknowledge_egress(consumer, &pending);
    }
    let mut expected = Vec::new();
    if replace {
        expected.extend([
            ("agent", false),
            ("session", false),
            ("metadata:during", false),
        ]);
    }
    expected.extend([
        ("metadata:during", true), // Current snapshot precedes journal facts.
        ("metadata:before", true),
        ("metadata:during", true),
        ("agent", false),
        ("session", false),
    ]);
    if !replace {
        expected.push(("metadata:paused", false));
    }
    expected.push(("draft:paused", false));
    if !replace {
        expected.push(("metadata:after", false));
    }
    expected.push(("draft:after", false));
    let actual: Vec<_> = observed
        .iter()
        .map(|(value, replay)| (value.as_str(), *replay))
        .collect();
    assert_eq!(actual, expected, "replace={replace}");
}

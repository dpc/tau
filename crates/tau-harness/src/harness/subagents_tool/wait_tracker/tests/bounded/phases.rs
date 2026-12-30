//! Provider join over two pending foreground calls. B backgrounds immediately
//! after installation. A foreground return is recoverable only if reserved.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Foreground(&'static str),
    Background(&'static str),
    Activation,
}

#[test]
fn bounded_mixed_join() {
    for a in ["completed", "error", "canceled"] {
        for b in ["completed", "error", "canceled"] {
            permutations(
                "mixed",
                &[
                    Event::Foreground(a),
                    Event::Background(b),
                    Event::Activation,
                ],
                (16, 6),
                replay,
            );
        }
    }
}

fn terminal(t: &mut WaitTracker, c: Call, label: &str) -> Vec<WaitReply> {
    let id = ToolCallId::from(c.name());
    let obs = c.identity().1;
    match (c, label) {
        (_, "canceled") => {
            t.record_tool_cancelled(&HashSet::from([id.clone()]), Some((&id, obs)))
                .replies
        }
        (Call::A, "completed") => t.record_tool_result(&foreground_result("a", "ok"), Some(obs)),
        (Call::A, "error") => t.record_tool_error(&foreground_error("a", "bad"), Some(obs)),
        (Call::B, "completed") => {
            t.record_background_result(&background_result("b", "ok"), Some(obs))
        }
        (Call::B, "error") => t.record_background_error(
            &background_error("b", "bad", None),
            Some(obs),
            BackgroundErrorOutcome::Error,
        ),
        _ => unreachable!(),
    }
}

fn replay(trace: &[Event]) {
    let mut t = WaitTracker::default();
    for c in [Call::A, Call::B] {
        track_call(&mut t, c.name(), c.identity().0);
    }
    let id = ToolCallId::from("w");
    t.retain_call_ref(id.clone(), call_ref(21, 0));
    let WaitTarget::ExactAll(ids) = t.bare_target(&HashMap::new()).expect("installed wait") else {
        panic!()
    };
    assert_eq!(ids, [ToolCallId::from("a"), ToolCallId::from("b")]);
    assert!(
        start_wait_all(&mut t, "w", &["a", "b"])
            .registration
            .is_some()
    );
    assert!(
        t.record_tool_result(&background_placeholder("b"), None)
            .is_empty()
    );
    assert!(t.is_backgrounded(&"b".into()));
    let mut foreground = None;
    let mut background = None;
    let mut interrupted = false;
    let mut committed = false;
    for &event in trace {
        let replies = match event {
            Event::Foreground(label) => {
                if !interrupted {
                    foreground = Some(label);
                }
                terminal(&mut t, Call::A, label)
            }
            Event::Background(label) => {
                background = Some(label);
                terminal(&mut t, Call::B, label)
            }
            Event::Activation => t.activate_waits(activate()),
        };
        if interrupted || committed {
            assert!(replies.is_empty());
        } else if event == Event::Activation {
            assert_eq!(replies.len(), 1);
            assert_eq!(
                outcome(&replies[0]),
                &ToolWaitOutcome::InterruptedByActivation {
                    activation: activate()
                }
            );
            interrupted = true;
        } else if let (Some(a), Some(b)) = (foreground, background) {
            let [reply]: [WaitReply; 1] = replies.try_into().expect("one wait reply");
            let ToolWaitOutcome::CompletionsDelivered { sources } = outcome(&reply) else {
                panic!()
            };
            assert_eq!(
                sources
                    .iter()
                    .map(|s| ((s.source_call, s.source_terminal), s.source_phase))
                    .collect::<Vec<_>>(),
                [
                    (Call::A.identity(), ToolSourcePhase::Foreground),
                    (Call::B.identity(), ToolSourcePhase::Background),
                ]
            );
            assert_eq!(
                reply_result(reply),
                CborValue::Map(vec![(
                    CborValue::Text("results".into()),
                    CborValue::Array(vec![expected_receipt("a", a), expected_receipt("b", b)])
                )])
            );
            for member in &ids {
                assert!(!t.is_consumed(member));
            }
            let (consumed, more) = t.commit_exact_all_wait(&id);
            assert_eq!(consumed, ids);
            assert!(more.is_empty());
            committed = true;
        } else {
            assert!(replies.is_empty());
        }
    }
    assert_eq!(
        t.exact_all_reservations.len(),
        if interrupted || committed { 0 } else { 2 }
    );
    if committed {
        assert!(ids.iter().all(|member| t.is_consumed(member)));
    }
    if interrupted {
        assert_eq!(
            t.oldest_completed_identity(),
            background.map(|_| Call::B.identity())
        );
        let returned = trace.iter().any(|e| matches!(e, Event::Foreground(_)));
        assert_eq!(
            t.exact_all_preflight_succeeds(&ids[..1]),
            !returned || foreground.is_some()
        );
        if let Some(label) = foreground {
            t.retain_call_ref("retry".into(), call_ref(22, 0));
            let reply = start_reply(start_wait_all(&mut t, "retry", &["a"]));
            assert_eq!(reply.wait_call_id.as_str(), "retry");
            let settlement = reply.settlement.as_ref().expect("retry settlement");
            assert_eq!(settlement.wait_call, call_ref(22, 0));
            let ToolWaitOutcome::CompletionsDelivered { sources } = &settlement.outcome else {
                panic!("retry must settle the released foreground receipt")
            };
            let [source] = sources.as_slice() else {
                panic!("expected only A")
            };
            assert_eq!(
                (source.source_call, source.source_terminal),
                Call::A.identity()
            );
            assert_eq!(source.source_phase, ToolSourcePhase::Foreground);
            assert_eq!(
                reply_result(reply),
                CborValue::Map(vec![(
                    CborValue::Text("results".into()),
                    CborValue::Array(vec![expected_receipt("a", label)])
                )])
            );
            assert_eq!(t.commit_exact_all_wait(&"retry".into()).0, ids[..1]);
        }
    }
}

//! A sole installed waiter claimed before either background terminal.
//! Resolve once; race a success, a cancellation and one activation.
//! Teardown freezes before source retirement. No journal or owner reuse.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Success,
    Cancellation,
    Activation,
    Rollback,
    Commit,
    TeardownCancel,
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Exact,
    Bare,
    Plural,
}

#[test]
fn bounded_manual_claims_and_teardown() {
    use Event::*;
    for mode in [Mode::Exact, Mode::Bare, Mode::Plural] {
        for resolution in [Rollback, Commit, TeardownCancel] {
            permutations(
                mode,
                &[Success, Cancellation, Activation, resolution],
                (65, 24),
                |trace| {
                    replay(trace, mode, resolution == TeardownCancel);
                },
            );
        }
    }
}

fn replay(trace: &[Event], mode: Mode, teardown: bool) {
    use Event::*;
    let mut t = WaitTracker::default();
    let id = ToolCallId::from("w");
    Call::A.declare(&mut t);
    Call::B.declare(&mut t);
    t.retain_call_ref(id.clone(), call_ref(21, 0));
    let start = match mode {
        Mode::Exact => start_wait_exact(&mut t, "w", "a"),
        Mode::Bare => start_wait_any(&mut t, "w"),
        Mode::Plural => start_wait_all(&mut t, "w", &["a", "b"]),
    };
    let registration = start.registration.expect("installed wait").0;
    if teardown {
        t.claim_wait_for_teardown(&id);
    } else {
        assert!(t.claim_wait_for_manual_compaction(&id));
    }
    assert!(!t.claim_wait_for_manual_compaction(&id));
    assert!(
        t.rollback_manual_compaction_claim(&"wrong".into())
            .is_empty()
    );

    let mut fifo = Vec::new();
    let mut winner = None;
    let mut retired = false;
    let mut claimed = true;
    for &event in trace {
        let replies = match event {
            Success => {
                fifo.push(Call::A);
                t.record_background_result(
                    &background_result("a", "ok"),
                    Some(Call::A.identity().1),
                )
            }
            Cancellation => {
                fifo.push(Call::B);
                let b = ToolCallId::from("b");
                t.record_tool_cancelled(
                    &HashSet::from([b.clone()]),
                    Some((&b, Call::B.identity().1)),
                )
                .replies
            }
            Activation => t.activate_waits(activate()),
            Rollback => {
                claimed = false;
                t.rollback_manual_compaction_claim(&id)
            }
            Commit | TeardownCancel => {
                claimed = false;
                retired = true;
                cancel(&mut t, registration);
                vec![]
            }
        };
        let ready = match mode {
            Mode::Bare => !fifo.is_empty(),
            Mode::Exact => fifo.contains(&Call::A),
            Mode::Plural => fifo.len() == 2,
        };
        if event == Activation || ready {
            winner.get_or_insert(event);
        }
        if !claimed
            && !retired
            && let Some(first) = winner
        {
            assert_eq!(replies.len(), 1);
            let reply = &replies[0];
            assert_eq!(
                reply.settlement.as_ref().expect("settlement").registration,
                Some(registration)
            );
            if first == Activation {
                assert_eq!(
                    outcome(reply),
                    &ToolWaitOutcome::InterruptedByActivation {
                        activation: activate()
                    }
                );
            } else if matches!(mode, Mode::Plural) {
                let ToolWaitOutcome::CompletionsDelivered { sources } = outcome(reply) else {
                    panic!("{mode:?}")
                };
                assert_eq!(
                    sources
                        .iter()
                        .map(|s| (s.source_call, s.source_terminal))
                        .collect::<Vec<_>>(),
                    [Call::A.identity(), Call::B.identity()]
                );
                assert!(t.has_pending_exact_all_commit(&id));
                let (ids, more) = t.commit_exact_all_wait(&id);
                assert_eq!(ids.len(), 2);
                assert!(more.is_empty());
                fifo.clear();
            } else {
                let c = if first == Success { Call::A } else { Call::B };
                let ToolWaitOutcome::CompletionDelivered {
                    source_call,
                    source_terminal,
                    ..
                } = *outcome(reply)
                else {
                    panic!("{mode:?}")
                };
                assert_eq!((source_call, source_terminal), c.identity());
                fifo.retain(|&v| v != c);
            }
            retired = true;
        } else {
            assert!(replies.is_empty(), "{mode:?}");
        }
    }
    assert_eq!(
        t.wait_claimed_for_manual_compaction(&id),
        claimed && !teardown
    );
    assert_eq!(
        t.exact_all_reservations.len(),
        if !retired && matches!(mode, Mode::Plural) {
            2
        } else {
            0
        }
    );
    if retired {
        assert!(t.rollback_manual_compaction_claim(&id).is_empty());
        for c in fifo {
            assert_eq!(t.oldest_completed_identity(), Some(c.identity()));
            let receipt = start_reply(start_wait_any(&mut t, "drain"));
            let label = if c == Call::A {
                "completed"
            } else {
                "canceled"
            };
            assert_eq!(reply_result(receipt), expected_receipt(c.name(), label));
        }
        assert!(t.oldest_completed_identity().is_none());
    }
    assert_eq!(t.into_discarded_call_ids().contains(&id), !retired);
}

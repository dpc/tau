//! One claimed input waiter. Event-loop order, not scheduler priority:
//! these are admitted activations and processed timers, not queued inputs.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Poll(bool),
    Activate,
    Rollback(bool),
    Cancel,
    TeardownCancel,
}

#[test]
fn bounded_deadline_races() {
    use Event::*;
    for resolution in [Rollback(false), Rollback(true), Cancel, TeardownCancel] {
        for poll in [Poll(false), Poll(true)] {
            permutations("input", &[resolution, poll, Activate], (16, 6), |trace| {
                replay(trace, resolution == TeardownCancel)
            });
        }
    }
}

fn replay(trace: &[Event], teardown: bool) {
    use Event::*;
    let mut t = WaitTracker::default();
    let id = ToolCallId::from("w");
    let start = Instant::now();
    let deadline = start + Duration::from_secs(60);
    t.retain_call_ref(id.clone(), call_ref(21, 0));
    let registration = t
        .handle_wait_invoke_at(
            id.clone(),
            wait_tool_name(),
            &wait_args_input(1),
            start,
            observation(),
        )
        .registration
        .expect("installed wait")
        .0;
    // Run teardown as a separate initial state even for prefixes before
    // cancellation (the claim itself is not a timer event).
    if teardown {
        t.claim_wait_for_teardown(&id);
    } else {
        assert!(t.claim_wait_for_manual_compaction(&id));
    }
    let mut claimed = true;
    let mut winner = None;
    let mut retired = false;
    let mut now = deadline - Duration::from_nanos(1);
    for &event in trace {
        if matches!(event, Poll(true) | Rollback(true)) {
            now = deadline;
        }
        let replies = match event {
            Activate => {
                winner.get_or_insert(ToolWaitOutcome::InputAvailable {
                    activation: activate(),
                });
                t.activate_waits(activate())
            }
            Poll(_) | Rollback(_) => {
                if now == deadline {
                    winner.get_or_insert(ToolWaitOutcome::TimedOut);
                }
                if matches!(event, Rollback(_)) {
                    claimed = false;
                    t.rollback_manual_compaction_claim_with_clock(&id, || now)
                } else {
                    t.expire_input_waits(now)
                }
            }
            Cancel | TeardownCancel => {
                retired = true;
                claimed = false;
                cancel(&mut t, registration);
                vec![]
            }
        };
        if !claimed
            && !retired
            && let Some(expected) = &winner
        {
            assert_eq!(replies.len(), 1);
            assert_eq!(outcome(&replies[0]), expected);
            assert_eq!(
                replies[0]
                    .settlement
                    .as_ref()
                    .expect("settlement")
                    .registration,
                Some(registration)
            );
            retired = true;
        } else {
            assert!(replies.is_empty());
        }
    }
    assert_eq!(
        t.wait_claimed_for_manual_compaction(&id),
        claimed && !teardown
    );
    assert_eq!(
        t.next_input_wait_deadline(),
        (!teardown && !retired && winner.is_none()).then_some(deadline)
    );
    assert_eq!(t.into_discarded_call_ids().contains(&id), !retired);
}

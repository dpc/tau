//! Bounded live check for SPEC-tau-harness-activating-input-wait, plural
//! transactions. Start with two background calls. Invoke once in either
//! order; optionally reuse A once while its completed declaration is reserved.
//! Allow one publication rejection before success, or interruption before
//! readiness. After invocation, interleave immediate direct (FIFO) bare reads
//! whenever eligible.
//! No journal, notices, claims, cancellation, time, or provider joins here.

mod claims;
mod notices;
mod phases;
mod time;

use tau_proto::{ObservationId, ToolWaitOutcome};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    A,
    B,
    NextA,
}

impl Call {
    fn name(self) -> &'static str {
        match self {
            Self::A | Self::NextA => "a",
            Self::B => "b",
        }
    }

    fn identity(self) -> (ToolCallRef, ObservationId) {
        (
            call_ref(self as u8 + 1, 0),
            ObservationId::from_bytes([self as u8 + 11; 16]),
        )
    }

    fn declare(self, tracker: &mut WaitTracker) {
        track_call(tracker, self.name(), self.identity().0);
        assert!(
            tracker
                .record_tool_result(&background_placeholder(self.name()), None)
                .is_empty()
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Complete(Call),
    Invoke([Call; 2]),
    ReuseA,
    Interrupt,
    RejectPublication,
    Publish,
    Bare,
}

/// A history of exact declarations, not display-keyed runtime slots.
/// Readiness and FIFO eligibility are derived, never taken from the tracker.
#[derive(Default)]
struct Oracle {
    /// Whether NextA has been declared.
    reused: bool,
    /// Successful background terminals in arrival order.
    completed: Vec<Call>,
    /// Receipts delivered by committed plural or immediate bare reads.
    consumed: Vec<Call>,
    /// Request order, retained even after resolution.
    request: Option<[Call; 2]>,
    /// Whether publication has already been rejected once.
    rejected: bool,
    /// Interrupted or committed.
    finished: bool,
}

impl Oracle {
    fn current(&self) -> [Call; 2] {
        [if self.reused { Call::NextA } else { Call::A }, Call::B]
    }

    fn reserved(&self) -> &[Call] {
        if self.finished {
            &[]
        } else {
            self.request.as_slice().as_flattened()
        }
    }

    fn ready(&self) -> bool {
        !self.reserved().is_empty() && self.reserved().iter().all(|c| self.completed.contains(c))
    }

    fn oldest(&self) -> Option<Call> {
        self.completed
            .iter()
            .copied()
            .find(|c| !self.consumed.contains(c) && !self.reserved().contains(c))
    }

    fn actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        for c in self.current() {
            if !self.completed.contains(&c) {
                actions.push(Action::Complete(c));
            }
        }
        if self.request.is_none() {
            actions.push(Action::Invoke([Call::A, Call::B]));
            actions.push(Action::Invoke([Call::B, Call::A]));
        } else {
            if !self.finished {
                if !self.reused && self.completed.contains(&Call::A) {
                    actions.push(Action::ReuseA);
                }
                if self.ready() {
                    if !self.rejected {
                        actions.push(Action::RejectPublication);
                    }
                    actions.push(Action::Publish);
                } else {
                    actions.push(Action::Interrupt);
                }
            }
            if self.oldest().is_some() {
                actions.push(Action::Bare);
            }
        }
        actions
    }

    fn consume(&mut self, c: Call) {
        assert!(self.completed.contains(&c) && !self.consumed.contains(&c));
        self.consumed.push(c);
    }

    fn step(&mut self, tracker: &mut WaitTracker, action: Action) {
        let was_ready = self.ready();
        let replies = match action {
            Action::Complete(c) => {
                self.completed.push(c);
                tracker.record_background_result(
                    &background_result(c.name(), "done"),
                    Some(c.identity().1),
                )
            }
            Action::Invoke(order) => {
                self.request = Some(order);
                tracker.retain_call_ref("all".into(), call_ref(21, 0));
                start_wait_all(tracker, "all", &order.map(Call::name))
                    .reply
                    .into_iter()
                    .collect()
            }
            Action::ReuseA => {
                self.reused = true;
                Call::NextA.declare(tracker);
                vec![]
            }
            Action::Interrupt => {
                self.finished = true;
                let activation = ObservationId::from_bytes([31; 16]);
                let replies = tracker.activate_waits(activation);
                assert_eq!(replies.len(), 1);
                assert_eq!(replies[0].wait_call_id, ToolCallId::from("all"));
                assert_eq!(
                    replies[0]
                        .settlement
                        .as_ref()
                        .expect("correlated settlement")
                        .outcome,
                    ToolWaitOutcome::InterruptedByActivation { activation }
                );
                vec![]
            }
            Action::RejectPublication => {
                // Rejection has no tracker callback: withhold commit. Probe
                // that a conflicting invocation cannot take over on retry.
                self.rejected = true;
                tracker.retain_call_ref("other".into(), call_ref(23, 0));
                // B is always reserved. A may now denote an already
                // consumed replacement, so check B first in that case.
                let targets = if self.consumed.contains(&Call::NextA) {
                    ["b", "a"]
                } else {
                    ["a", "b"]
                };
                let conflict = start_reply(start_wait_all(tracker, "other", &targets));
                assert_eq!(
                    conflict.settlement.expect("conflict settlement").outcome,
                    ToolWaitOutcome::Rejected {
                        reason: tau_proto::WaitRejectionReason::DuplicateExactWait
                    }
                );
                assert!(matches!(conflict.kind, WaitReplyKind::Error { .. }));
                vec![]
            }
            Action::Publish => {
                let (ids, replies) = tracker.commit_exact_all_wait(&"all".into());
                let order = self.request.expect("plural request");
                // Only current display slots are returned for notice cleanup.
                let current: Vec<_> = order
                    .into_iter()
                    .filter(|c| self.current().contains(c))
                    .map(|c| ToolCallId::from(c.name()))
                    .collect();
                assert_eq!(ids, current);
                for c in order {
                    self.consume(c);
                }
                self.finished = true;
                replies
            }
            Action::Bare => {
                let c = self.oldest().expect("eligible completion");
                tracker.retain_call_ref("bare".into(), call_ref(22, self.consumed.len() as u32));
                let reply = start_reply(start_wait_any(tracker, "bare"));
                let ToolWaitOutcome::CompletionDelivered {
                    source_call,
                    source_terminal,
                    ..
                } = reply
                    .settlement
                    .as_ref()
                    .expect("correlated settlement")
                    .outcome
                else {
                    panic!("expected bare receipt")
                };
                assert_eq!((source_call, source_terminal), c.identity());
                assert_eq!(reply_result(reply), expected_receipt(c.name(), "completed"));
                self.consume(c);
                vec![]
            }
        };
        if !was_ready && self.ready() {
            assert_eq!(replies.len(), 1);
            let reply = replies.into_iter().next().expect("plural reply");
            assert_eq!(reply.wait_call_id, ToolCallId::from("all"));
            let ToolWaitOutcome::CompletionsDelivered { sources } = &reply
                .settlement
                .as_ref()
                .expect("correlated settlement")
                .outcome
            else {
                panic!("expected plural receipt")
            };
            let order = self.request.expect("plural request");
            assert_eq!(
                sources
                    .iter()
                    .map(|s| (s.source_call, s.source_terminal))
                    .collect::<Vec<_>>(),
                order.map(Call::identity)
            );
            assert_eq!(
                reply_result(reply),
                CborValue::Map(vec![(
                    CborValue::Text("results".into()),
                    CborValue::Array(
                        order
                            .map(|c| expected_receipt(c.name(), "completed"))
                            .into()
                    )
                )])
            );
        } else {
            assert!(replies.is_empty());
        }
    }

    fn check(&self, tracker: &mut WaitTracker) {
        let id = ToolCallId::from("all");
        assert_eq!(tracker.has_pending_exact_all_commit(&id), self.ready());
        assert_eq!(
            tracker.pending_exact_all_commits.len(),
            usize::from(self.ready())
        );
        assert_eq!(
            tracker.exact_all_waits.len(),
            usize::from(!self.reserved().is_empty() && !self.ready())
        );
        assert_eq!(tracker.exact_all_reservations.len(), self.reserved().len());
        for (i, &c) in self.reserved().iter().enumerate() {
            let (reference, terminal) = c.identity();
            assert_eq!(tracker.exact_all_reservations.get(&reference), Some(&id));
            let wait = if self.ready() {
                &tracker.pending_exact_all_commits[&id]
            } else {
                &tracker.exact_all_waits[&id]
            };
            assert_eq!(wait.members.len(), 2);
            let member = &wait.members[i];
            assert_eq!(member.call_ref, reference);
            assert_eq!(
                member.completion.map(|v| v.terminal),
                self.completed.contains(&c).then_some(terminal)
            );
        }
        if self.finished {
            // A duplicate or late commit must not consume another generation.
            let (ids, replies) = tracker.commit_exact_all_wait(&id);
            assert!(ids.is_empty() && replies.is_empty());
        }
        for c in self.current() {
            let id = ToolCallId::from(c.name());
            assert_eq!(tracker.call_ref(&id), Some(c.identity().0));
            assert_eq!(tracker.is_backgrounded(&id), !self.completed.contains(&c));
            assert_eq!(tracker.is_consumed(&id), self.consumed.contains(&c));
            assert_eq!(
                tracker.is_completed(&id),
                self.completed.contains(&c) && !self.consumed.contains(&c)
            );
        }
        // Selection can prune tombstones. Only probe at the end of replay.
        assert_eq!(
            tracker.oldest_completed_identity(),
            self.oldest().map(Call::identity)
        );
    }
}

fn replay(trace: &[Action]) -> Oracle {
    let mut tracker = WaitTracker::default();
    let mut oracle = Oracle::default();
    for c in oracle.current() {
        c.declare(&mut tracker);
    }
    for &action in trace {
        oracle.step(&mut tracker, action);
    }
    oracle.check(&mut tracker);
    oracle
}

#[test]
fn bounded_plural_traces() {
    // No merging: hidden queue history may affect later behavior. BFS gives
    // the shortest failing prefix, including for production panics.
    let mut queue = VecDeque::from([Vec::new()]);
    let mut prefixes = 0;
    let mut leaves = 0;
    while let Some(trace) = queue.pop_front() {
        prefixes += 1;
        let oracle = std::panic::catch_unwind(|| replay(&trace)).unwrap_or_else(|panic| {
            eprintln!("shortest failing trace: {trace:?}");
            std::panic::resume_unwind(panic)
        });
        let actions = oracle.actions();
        if actions.is_empty() {
            assert!(oracle.finished, "{trace:?}");
            assert_eq!(oracle.completed.len(), oracle.consumed.len(), "{trace:?}");
            leaves += 1;
        }
        // Longest path: invoke, reuse, interrupt, three completions and
        // three bare reads. Fail rather than silently cutting off a branch.
        assert!(trace.len() < 9 || actions.is_empty(), "{trace:?}");
        for action in actions {
            let mut next = trace.clone();
            next.push(action);
            queue.push_back(next);
        }
    }
    assert_eq!((prefixes, leaves), (969, 316));
}

/// Replay every prefix of every permutation, shortest first. Each distinct
/// event occurs once. Counts pin both the alphabet and the traversal.
fn permutations<E: Copy + Eq + std::fmt::Debug>(
    scenario: impl std::fmt::Debug,
    events: &[E],
    expected: (usize, usize),
    replay: impl Fn(&[E]),
) {
    let mut queue = VecDeque::from([Vec::new()]);
    let mut counts = (0, 0);
    while let Some(trace) = queue.pop_front() {
        counts.0 += 1;
        counts.1 += usize::from(trace.len() == events.len());
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay(&trace))).unwrap_or_else(
            |panic| {
                eprintln!("shortest failing trace for {scenario:?} in {events:?}: {trace:?}");
                std::panic::resume_unwind(panic)
            },
        );
        for &event in events {
            if !trace.contains(&event) {
                let mut next = trace.clone();
                next.push(event);
                queue.push_back(next);
            }
        }
    }
    assert_eq!(counts, expected);
}

fn cancel(t: &mut WaitTracker, registration: ObservationId) -> WaitCancel {
    let result = t.record_tool_cancelled(&HashSet::from(["w".into()]), None);
    assert!(result.replies.is_empty());
    assert_eq!(result.cancelled_waits.len(), 1);
    assert_eq!(result.cancelled_waits[0].registration, Some(registration));
    assert_eq!(result.cancelled_waits[0].call_id.as_str(), "w");
    result
}

fn activate() -> ObservationId {
    ObservationId::from_bytes([91; 16])
}

fn outcome(reply: &WaitReply) -> &ToolWaitOutcome {
    assert_eq!(reply.wait_call_id.as_str(), "w");
    let settlement = reply.settlement.as_ref().expect("settlement");
    assert!(settlement.registration.is_some());
    &settlement.outcome
}

//! SPEC-tau-ext-shell-directory-locking: one direct declaration at one
//! extension, below scheduler capacity. Explore incremental admission versus
//! last-output drop; drain at every cut. No nested calls or worker timing.

use std::sync::mpsc;

use tau_proto::{Event, HarnessInputMessage};

use super::*;
use crate::tool_lifecycle::{CancelOutcome, ToolLifecycleRegistry};

const IDS: [&str; 5] = ["update", "a", "b", "unlock", "tail"];
const DEPENDS: [&[usize]; 5] = [&[], &[0], &[0], &[1, 2], &[3]];

#[derive(Clone, Copy, Debug)]
enum Step {
    Admit(usize),
    Settle(usize),
}

#[derive(Debug)]
struct Plan {
    /// Length of the executable prefix. A barrier outside it was missing;
    /// a barrier ending a short prefix failed.
    prefix: usize,
    /// Cancel A before crossing the effect boundary, or just after.
    early: bool,
}

fn start(i: usize, declaration: ObservationId, cwd: &CwdState) -> Start {
    let agent = AgentId::parse("owner").expect("owner");
    let local = ToolName::new(if matches!(i, 0 | 3) {
        DIR_LOCK_TOOL_NAME
    } else {
        "read"
    });
    Start {
        cwd: cwd.snapshot(&agent),
        invoke: ToolStarted {
            agent_id: agent,
            call_id: IDS[i].into(),
            tool_name: local.clone(),
            arguments: tau_proto::json_to_cbor(&serde_json::json!({})),
            originator: tau_proto::PromptOriginator::User,
            parent_call_id: None,
            model_visible_name: None,
            invocation_policy: tau_proto::ToolInvocationPolicy {
                response_phase: Some(Box::new(tau_proto::ToolResponsePhase {
                    declaration,
                    preceding_barriers: [0, 1, 1, 1, 2][i],
                })),
                ..Default::default()
            },
        },
        local,
    }
}

impl Plan {
    fn missing(&self, i: usize) -> bool {
        i == self.prefix && matches!(i, 0 | 3)
    }

    fn enumerate(&self, steps: &mut Vec<Step>, next: usize, done: [bool; 5]) -> usize {
        if next == IDS.len() && done[..self.prefix].iter().all(|v| *v) {
            self.replay(steps);
            return 1;
        }
        let mut total = 0;
        if next < IDS.len() {
            steps.push(Step::Admit(next));
            total += self.enumerate(steps, next + 1, done);
            steps.pop();
        }
        for i in 0..next.min(self.prefix) {
            if !done[i] && DEPENDS[i].iter().all(|&j| done[j]) {
                let mut finished = done;
                finished[i] = true;
                steps.push(Step::Settle(i));
                total += self.enumerate(steps, next, finished);
                steps.pop();
            }
        }
        total
    }

    fn replay(&self, steps: &[Step]) {
        let declaration = ObservationId::random();
        let grant = ObservationId::random();
        let (tx, rx) = mpsc::channel();
        let tx = Output::channel(tx);
        let cwd = CwdState::new();
        let mut orders = Orders::default();
        let mut running: [Option<(Start, Output)>; 5] = std::array::from_fn(|_| None);
        let mut done = [false; 5];
        let mut admitted = 0;
        for (cut, step) in steps.iter().enumerate() {
            let trace = format!("{self:?} {:?}", &steps[..=cut]);
            let mut ready = vec![];
            match *step {
                Step::Admit(i) => {
                    admitted += 1;
                    if !self.missing(i) {
                        ready.extend(orders.admit(start(i, declaration, &cwd), &tx));
                    }
                }
                Step::Settle(i) => {
                    let (start, out) = running[i].take().expect("dispatched");
                    let dispatch = out.dispatch.as_ref().expect("scoped");
                    match i {
                        0 if self.prefix > 1 => {
                            dispatch.succeeded(Change::Acquired("/dir".into(), grant))
                        }
                        3 if self.prefix == 5 => {
                            dispatch.succeeded(Change::Released("/dir".into()))
                        }
                        1 => {
                            // A worker hands off its last output to the
                            // lifecycle. Neither progress nor a cancellation
                            // terminal releases it.
                            let registry = ToolLifecycleRegistry::default();
                            let id = start.invoke.call_id.clone();
                            let life = registry.admit(
                                id.clone(),
                                start.local,
                                start.invoke.agent_id.clone(),
                                out.clone(),
                            );
                            out.report_tool_progress(
                                crate::dir_lock::waiting_progress(&start.invoke, &[], None).0,
                            )
                            .expect("progress");
                            drop(out);
                            assert!(orders.drain(&cwd, &tx).is_empty(), "{trace}");
                            if !self.early {
                                assert!(life.start_effect());
                            }
                            let expected = if self.early {
                                CancelOutcome::PreventedEffect
                            } else {
                                CancelOutcome::EffectStarted
                            };
                            assert_eq!(registry.cancel(&id), Some(expected), "{trace}");
                            assert_eq!(life.start_effect(), !self.early, "{trace}");
                            assert_eq!(life.effect_cancel_requested(), !self.early, "{trace}");
                            assert!(orders.drain(&cwd, &tx).is_empty(), "{trace}");
                            life.finish();
                        }
                        4 => {}
                        _ => start.reject(&out, "ordinary error or failed barrier"),
                    }
                    done[i] = true;
                }
            }
            ready.extend(orders.drain(&cwd, &tx));
            for (start, out) in ready {
                let i = IDS
                    .iter()
                    .position(|&id| start.invoke.call_id.as_str() == id)
                    .expect("declared");
                let grants = &out.dispatch.as_ref().expect("scope").grants;
                let expected = if matches!(i, 1..=3) {
                    Grants::from([("/dir".into(), grant)])
                } else {
                    Grants::new()
                };
                assert_eq!(**grants, expected, "{trace}");
                assert!(running[i].replace((start, out)).is_none(), "{trace}");
            }
            for i in 0..IDS.len() {
                let runnable = i < admitted.min(self.prefix)
                    && !done[i]
                    && DEPENDS[i].iter().all(|&j| done[j]);
                assert_eq!(running[i].is_some(), runnable, "{trace} call {}", IDS[i]);
            }
        }
        let mut skipped = vec![];
        for msg in rx.try_iter() {
            if let HarnessInputMessage::Emit(e) = msg
                && let Event::ToolErrorReported(error) = e.event.as_ref()
                && error
                    .display
                    .as_ref()
                    .is_some_and(|d| d.status_text == SKIPPED)
            {
                skipped.push(error.call_id.to_string());
            }
        }
        let expected: Vec<_> = (self.prefix..IDS.len())
            .filter(|&i| !self.missing(i))
            .map(|i| IDS[i])
            .collect();
        assert_eq!(skipped, expected, "{self:?} {steps:?}");
    }
}

#[test]
fn bounded_direct_barriers() {
    for early in [false, true] {
        for (prefix, count) in [(0, 1), (1, 5), (3, 50), (4, 74), (5, 74)] {
            if early && prefix < 2 {
                continue; // A never dispatched, so there's no cancellation cut.
            }
            let plan = Plan { prefix, early };
            assert_eq!(
                plan.enumerate(&mut vec![], 0, [false; 5]),
                count,
                "{plan:?}"
            );
        }
    }
}

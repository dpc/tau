//! SPEC-tool-cancellation-scheduling. Explore the admission/commit seam,
//! not interceptor ordering: take the parked facts and deliver callbacks
//! independently (even in reverse, stronger than ordinary FIFO publication).

use super::*;

#[derive(Clone, Copy, Debug)]
enum Step {
    OldInfo,
    Replace,
    NewInfo,
    Expire,
    Receipt,
    Retire,
}

use Step::*;

#[test]
fn bounded_cancellation_revisions() {
    // At t=0 accept delay 2. Replace at t=1, advance to t=3. Insert
    // both callbacks and producer receipt/retirement in every order
    // respecting causality and receipt after replacement. No merging.
    let mut traces = 0;
    let mut submissions = [0; 2];
    for delay in [0, 2] {
        for new_info in 1..=2 {
            for receipt in 1..=3 {
                for retire in receipt + 1..=4 {
                    // Amortize fixture startup across disjoint invocations.
                    // Retire each target before touching the next.
                    let targets = ["a", "b", "c", "d", "e", "f"];
                    let (_td, mut h) = setup_routed_test_tool_calls(&targets, "slow");
                    intercept_cancellation(
                        &mut h,
                        tau_proto::EventName::TOOL_CANCELLATION_SCHEDULED,
                    );
                    for (old_info, target) in targets.into_iter().enumerate() {
                        let mut steps = vec![Replace, Expire];
                        steps.insert(new_info, NewInfo);
                        steps.insert(receipt, Receipt);
                        steps.insert(retire, Retire);
                        steps.insert(old_info, OldInfo);
                        submissions[usize::from(delay > 0)] +=
                            usize::from(run(&mut h, target.into(), delay, &steps));
                        traces += 1;
                    }
                    h.shutdown().expect("shutdown");
                }
            }
        }
    }
    assert_eq!(traces, 144);
    assert_eq!(submissions, [24, 12]);
}

fn run(h: &mut Harness, target: ToolCallId, delay: u64, steps: &[Step]) -> bool {
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    let accept = |h: &mut Harness, at, timeout| {
        h.tool_routing
            .tool_runtime
            .cancellation
            .fixed_acceptance_time = Some(at);
        h.enqueue_tool_cancellation(&owner, None, target.clone(), timeout, None)
            .expect("accept");
        let Event::ToolCancellationScheduled(info) = h
            .runtime_io
            .publication
            .pending_intercept
            .take()
            .expect("parked")
            .event
        else {
            panic!("expected schedule")
        };
        assert_eq!((&info.target_call_id, info.timeout), (&target, timeout));
        info
    };
    let start = Instant::now();
    let old = accept(h, start, 2);
    let mut replacement = None;
    let mut now = start;
    let mut submitted = false;
    for (i, step) in steps.iter().enumerate() {
        let prefix = &steps[..=i];
        let trace = (delay, prefix);
        match step {
            OldInfo => h.commit_tool_cancellation_schedule(&old),
            Replace => {
                now = start + Duration::from_secs(1);
                let new = accept(h, now, delay);
                assert!(new.revision > old.revision, "{trace:?}");
                replacement = Some(new);
            }
            NewInfo => {
                h.commit_tool_cancellation_schedule(replacement.as_ref().expect("replacement"))
            }
            Expire => now = start + Duration::from_secs(3),
            // Split producer acceptance from terminal cleanup as for a
            // retained report; the final result itself takes the real path.
            Receipt => {
                h.tool_routing
                    .tool_runtime
                    .terminal_report_receipts
                    .insert(target.clone(), now);
            }
            Retire => h
                .handle_extension_event(
                    "conn-owner",
                    TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
                        target.as_str(),
                        "slow",
                        "finished",
                    ))),
                )
                .expect("terminal"),
        }
        let received = prefix.iter().any(|s| matches!(s, Receipt));
        let retired = prefix.iter().any(|s| matches!(s, Retire));
        let armed = if replacement.is_some() {
            prefix
                .iter()
                .any(|s| matches!(s, NewInfo))
                .then_some(1 + delay)
        } else {
            prefix.iter().any(|s| matches!(s, OldInfo)).then_some(2)
        }
        .map(|seconds| start + Duration::from_secs(seconds));
        if !received && armed.is_some_and(|due| due <= now) {
            submitted = true;
        }
        for _ in 0..2 {
            h.process_tool_cancellation_deadlines(now);
            assert_eq!(
                effective_requests(h, &target),
                usize::from(submitted),
                "{trace:?}"
            );
        }
        assert_eq!(
            h.next_tool_cancellation_deadline(),
            armed.filter(|due| !retired && now < *due),
            "{trace:?}"
        );
        assert_eq!(
            h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(&target),
            !retired,
            "{trace:?}"
        );
        assert_eq!(
            tool_result_count(h, target.as_str()),
            usize::from(retired),
            "{trace:?}"
        );
        assert!(
            !event_log_contains_any_source(
                h,
                |e| matches!(e,Event::ToolCancelled(c) if c.call_id == target)
            ),
            "{trace:?}"
        );
        if submitted || received {
            let expected = if received {
                "tool-already-completed"
            } else {
                "cancellation-already-requested"
            };
            assert_eq!(
                h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None),
                Err(expected.to_owned()),
                "{trace:?}"
            );
        }
    }
    submitted
}

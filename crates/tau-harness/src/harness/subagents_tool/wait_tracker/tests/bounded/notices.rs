//! One completed member, B still pending. Model the queue boundary by
//! supplying the class actually removed/blocked; None means no obligation.
//! Check the tracker effects, not delivery by the external prompt queue.
use super::*;

#[test]
fn bounded_notice_release() {
    for class in [
        None,
        Some(CompletionNoticeClass::Passive),
        Some(CompletionNoticeClass::Activating),
    ] {
        for before in [false, true] {
            for reuse in [false, true] {
                for interrupt in [false, true] {
                    let case = (class, before, reuse, interrupt);
                    std::panic::catch_unwind(|| check(class, before, reuse, interrupt))
                        .unwrap_or_else(|panic| {
                            eprintln!("notice (class, precompleted, reuse, interrupt): {case:?}");
                            std::panic::resume_unwind(panic)
                        });
                }
            }
        }
    }
}

fn check(class: Option<CompletionNoticeClass>, before: bool, reuse: bool, interrupt: bool) {
    let mut t = WaitTracker::default();
    Call::A.declare(&mut t);
    Call::B.declare(&mut t);
    let id = ToolCallId::from("w");
    let a = ToolCallId::from("a");
    let (source_call, source_terminal) = Call::A.identity();
    let complete = |t: &mut WaitTracker| {
        assert!(
            t.record_background_result(&background_result("a", "done"), Some(source_terminal))
                .is_empty()
        );
    };
    if before {
        complete(&mut t);
    }
    t.retain_call_ref(id.clone(), call_ref(21, 0));
    let start = start_wait_all(&mut t, "w", &["a", "b"]);
    assert_eq!(start.suppress_call_ids, [a.clone(), "b".into()]);
    assert!(start.reply.is_none());
    if before {
        t.record_exact_all_notice_suppressed(&id, &a, class);
    } else {
        complete(&mut t);
        if let Some(class) = class {
            t.record_exact_all_notice_blocked(&a, class);
        }
    }
    if reuse {
        Call::NextA.declare(&mut t);
        assert!(
            t.record_background_result(
                &background_result("a", "new"),
                Some(Call::NextA.identity().1)
            )
            .is_empty()
        );
        // Even a notification about the replacement cannot change A's debt.
        t.record_exact_all_notice_blocked(&a, CompletionNoticeClass::Activating);
    }
    let (restore, release) = if interrupt {
        let [reply] = t
            .activate_waits(activate())
            .try_into()
            .expect("one wait reply");
        assert!(reply.unsuppress_call_ids.is_empty() && reply.unsuppress_call_id.is_none());
        (reply.unsuppress_notices, reply.release_suppression_call_ids)
    } else {
        let cancelled = cancel(&mut t, start.registration.expect("installed wait").0);
        assert!(cancelled.unsuppress_call_ids.is_empty());
        (
            cancelled.unsuppress_notices,
            cancelled.release_suppression_call_ids,
        )
    };
    let expected = class.map(|class| CompletionNotice {
        class,
        call_id: a.clone(),
        source_call,
        source_terminal,
    });
    assert_eq!(restore, expected.as_slice());
    let mut released = vec![ToolCallId::from("b")];
    if class.is_none() {
        released.insert(0, a);
    }
    assert_eq!(release, released);
    assert!(t.activate_waits(activate()).is_empty());
    assert_eq!(t.oldest_completed_identity(), Some(Call::A.identity()));
    let drain = start_wait_any(&mut t, "read");
    if reuse {
        assert!(drain.suppress_call_id.is_none() && drain.suppress_call_ids.is_empty());
        assert_eq!(
            start_reply(drain).remove_pending_notices,
            expected.as_slice()
        );
        assert_eq!(t.oldest_completed_identity(), Some(Call::NextA.identity()));
    } else {
        assert_eq!(drain.suppress_call_id, Some("a".into()));
        assert!(t.oldest_completed_identity().is_none());
    }
}

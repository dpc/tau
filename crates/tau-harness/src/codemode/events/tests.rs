use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

use super::*;

fn start(max_handles: usize, max_entries: usize, max_bytes: usize) -> Events {
    let mut events = Events::new(Limits {
        max_handles,
        max_entries,
        terminal_bytes: max_bytes,
        update_bytes: max_bytes,
    });
    events.handoff();
    events
}
fn admit(events: &mut Events) -> u64 {
    let Admission::Live(h) = events.allocate(false, false, None).expect("issue handle") else {
        panic!("rejected")
    };
    h
}
fn select(events: &mut Events, handles: &[u64]) -> Receiver<Value> {
    let (tx, rx) = sync_channel(1);
    events.select(handles.to_vec(), tx);
    rx
}
fn wait(events: &mut Events, h: u64) -> Receiver<Value> {
    let (tx, rx) = sync_channel(1);
    events.wait(h, tx);
    rx
}

#[test]
fn idle_reclamation_requires_consuming_every_terminal() {
    let mut ev = start(2, 2, 256);
    let first = admit(&mut ev);
    let last = admit(&mut ev);
    let reply = wait(&mut ev, first);
    assert!(!ev.reclaimable());
    ev.arrive(first, Some(json!({"result":1})), true);
    reply.try_recv().expect("wait completed");
    ev.idle();
    assert!(!ev.reclaimable());
    ev.arrive(last, Some(json!({"result":2})), true);
    assert!(!ev.reclaimable());
    ev.handoff();
    wait(&mut ev, last).try_recv().expect("consume result");
    assert!(!ev.reclaimable());
    ev.idle();
    assert!(ev.reclaimable());
}

#[test]
fn idle_omission_and_progress_pressure_preserve_aggregate_custody() {
    let mut ev = start(3, 3, 256);
    let a = admit(&mut ev);
    let b = admit(&mut ev);
    let c = admit(&mut ev);
    let awaiting = wait(&mut ev, a);
    ev.arrive(b, Some(json!({"result":"before idle"})), true);
    ev.arrive(a, Some(json!({"result":1})), true);
    assert_eq!(
        awaiting.try_recv().expect("immediate reply"),
        json!({"ok":{"result":1}})
    );
    ev.idle();
    ev.arrive(c, Some(json!({"result":"while idle"})), true);
    ev.handoff();
    let d = admit(&mut ev);
    for n in 0..20 {
        ev.arrive(d, Some(json!({"update":n})), false);
    }
    let progress = select(&mut ev, &[d]).try_recv().expect("immediate reply");
    assert!(progress["ok"][1].get("update").is_some());
    let parked = wait(&mut ev, d);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    ev.arrive(d, Some(json!({"result":"independent"})), true);
    assert_eq!(
        parked.try_recv().expect("immediate reply"),
        json!({"ok":{"result":"independent"}})
    );
    for (h, value) in [(c, "while idle"), (b, "before idle")] {
        assert_eq!(
            wait(&mut ev, h).try_recv().expect("immediate reply"),
            json!({"ok":{"result":value}})
        );
    }
    assert!(ev.queue.is_empty());
    assert_eq!(ev.bytes, [0; 2]);
}

#[test]
fn trimming_and_rejection_bound_even_empty_results_and_report_expiry() {
    let mut ev = start(1, 2, 128);
    let live = admit(&mut ev);
    for _ in 0..1000 {
        assert!(matches!(
            ev.allocate(false, false, None),
            Ok(Admission::Rejected(_))
        ));
        assert!(ev.entries[1] <= 2);
        assert!(ev.bytes[1] <= 128);
    }
    assert!(
        wait(&mut ev, 2).try_recv().expect("immediate reply")["ok"]["error"]
            .as_str()
            .expect("error message")
            .contains("retention")
    );
    assert!(
        select(&mut ev, &[3]).try_recv().expect("immediate reply")["error"]
            .as_str()
            .expect("error message")
            .contains("retention")
    );
    assert_eq!(
        select(&mut ev, &[1001])
            .try_recv()
            .expect("immediate reply"),
        json!({"ok":[1001,{"error":"nested call capacity reached"}]})
    );
    assert_eq!(
        wait(&mut ev, 1000).try_recv().expect("immediate reply"),
        json!({"ok":{"error":"nested call capacity reached"}})
    );
    ev.arrive(live, Some(json!({"result":null})), true);
    assert_eq!(
        wait(&mut ev, live).try_recv().expect("immediate reply"),
        json!({"ok":{"result":null}})
    );
    for _ in 0..100 {
        let h = admit(&mut ev);
        ev.arrive(h, Some(json!({"result":null})), true);
    }
    assert_eq!(ev.queue.len(), 2);
}

#[test]
fn byte_budget_and_oversized_terminals_produce_explicit_loss() {
    let mut ev = start(8, 32, 72);
    let a = admit(&mut ev);
    let b = admit(&mut ev);
    let c = admit(&mut ev);
    for h in [a, b] {
        ev.arrive(h, Some(json!({"result":"x".repeat(40)})), true);
    }
    assert!(
        select(&mut ev, &[a])
            .try_recv()
            .expect("immediate reply")
            .get("error")
            .is_some()
    );
    assert_eq!(
        wait(&mut ev, b).try_recv().expect("immediate reply")["ok"]["result"],
        "x".repeat(40)
    );
    ev.arrive(c, Some(json!({"result":"x".repeat(300)})), true);
    assert!(
        wait(&mut ev, c).try_recv().expect("immediate reply")["ok"]["error"]
            .as_str()
            .expect("error message")
            .contains("limit")
    );
    let mut deep = start(1, 1, 1000);
    let h = admit(&mut deep);
    let nested = (0..128).fold(Value::Null, |v, _| Value::Array(vec![v]));
    deep.arrive(h, Some(nested), true);
    assert!(wait(&mut deep, h).try_recv().expect("deep terminal")["ok"]["error"].is_string());
    assert_eq!(ev.bytes, [0; 2]);
}

#[test]
fn cancel_interrupts_pending_and_subsequent_waits_without_consuming_results() {
    let mut ev = start(2, 2, 100);
    let h = admit(&mut ev);
    let rx = wait(&mut ev, h);
    ev.cancel_wait();
    assert_eq!(
        rx.try_recv().expect("immediate reply"),
        json!({"interrupt":true})
    );
    ev.arrive(h, Some(json!({"result":7})), true);
    assert_eq!(
        select(&mut ev, &[h]).try_recv().expect("immediate reply"),
        json!({"interrupt":true})
    );
    ev.handoff();
    assert_eq!(
        select(&mut ev, &[h]).try_recv().expect("immediate reply"),
        json!({"ok":[h,{"result":7}]})
    );
    assert_eq!(
        select(&mut ev, &[h]).try_recv().expect("immediate reply"),
        json!({"ok":null})
    );
    assert!(wait(&mut ev, h).try_recv().expect("immediate reply")["ok"]["error"].is_string());
    assert!(
        select(&mut ev, &[h + 1])
            .try_recv()
            .expect("immediate reply")["error"]
            .is_string()
    );
}

#[test]
fn escaped_terminals_evict_the_oldest_sibling_across_idle_and_fit_parked_wait() {
    let mut ev = Events::new(Limits {
        max_handles: 4,
        max_entries: 4,
        update_bytes: 64,
        terminal_bytes: 8 * 1024 * 1024,
    });
    ev.handoff();
    let oldest = admit(&mut ev);
    let newer = admit(&mut ev);
    let last = admit(&mut ev);
    let updates = admit(&mut ev);
    let escaped = || Some(json!({"result":"\x01".repeat(1024*1024)}));
    ev.arrive(oldest, escaped(), true);
    ev.arrive(newer, Some(json!({"result":42})), true);
    ev.idle();
    ev.handoff();
    ev.arrive(updates, Some(json!({"update":"x".repeat(65)})), false);
    assert_eq!(
        select(&mut ev, &[updates])
            .try_recv()
            .expect("immediate reply")["ok"][1]["update"]["omitted"],
        true
    );
    let reply = wait(&mut ev, last);
    ev.arrive(last, escaped(), true);
    assert_eq!(
        reply.try_recv().expect("immediate reply")["ok"]["result"]
            .as_str()
            .expect("text")
            .len(),
        1024 * 1024
    );
    assert!(
        wait(&mut ev, oldest).try_recv().expect("immediate reply")["ok"]["error"]
            .as_str()
            .expect("text")
            .contains("retention")
    );
    assert_eq!(
        wait(&mut ev, newer).try_recv().expect("immediate reply")["ok"]["result"],
        42
    );
}

fn resolve(ev: &mut Events, terminals: &[u64], updates: &[u64]) -> Receiver<Value> {
    let (tx, rx) = sync_channel(1);
    ev.resolve(terminals.to_vec(), updates.to_vec(), tx);
    rx
}

#[test]
fn resolution_splits_interest_and_retains_aggregates_across_handoff() {
    let mut ev = start(3, 3, 256);
    let (a, b, c) = (admit(&mut ev), admit(&mut ev), admit(&mut ev));
    let parked = resolve(&mut ev, &[a], &[b, c]);
    assert!(!ev.wants(a, false));
    ev.arrive(a, Some(json!({"update":0})), false);
    ev.arrive(c, Some(json!({"update":1})), false);
    assert_eq!(
        parked.try_recv().expect("immediate response"),
        json!({"ok":[c,true,{"update":1}]})
    );
    ev.arrive(b, Some(json!({"update":2})), false);
    ev.arrive(a, Some(json!({"result":3})), true);
    assert_eq!(
        resolve(&mut ev, &[a], &[b])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[b,true,{"update":2}]})
    );
    assert_eq!(
        resolve(&mut ev, &[a], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[a,false,{"result":3}]})
    );
    let end = resolve(&mut ev, &[b], &[b]);
    ev.arrive(b, Some(json!({"cancelled":true})), true);
    assert_eq!(
        end.try_recv().expect("immediate response"),
        json!({"ok":[b,true,null]})
    );
    let interrupted = resolve(&mut ev, &[c], &[]);
    ev.cancel_wait();
    assert_eq!(
        interrupted.try_recv().expect("immediate response"),
        json!({"interrupt":true})
    );
    ev.idle();
    ev.arrive(c, Some(json!({"result":4})), true);
    assert!(!ev.reclaimable());
    ev.handoff();
    assert_eq!(
        resolve(&mut ev, &[b, c], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[b,false,{"cancelled":true}]})
    );
    assert_eq!(
        resolve(&mut ev, &[c], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[c,false,{"result":4}]})
    );
    assert_eq!(
        resolve(&mut ev, &[c], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[c,false,{"error":"tool result already consumed"}]})
    );
    ev.idle();
    assert!(ev.reclaimable());
}

#[test]
fn mixed_expiry_unknown_and_capacity_rejection_remain_per_handle() {
    let mut ev = start(1, 1, 256);
    let live = admit(&mut ev);
    let Admission::Rejected(expired) = ev.allocate(false, false, None).expect("admission") else {
        panic!()
    };
    let Admission::Live(cancel) = ev.allocate(false, true, None).expect("admission") else {
        panic!()
    };
    let Admission::Rejected(rejected) = ev.allocate(false, true, None).expect("admission") else {
        panic!()
    };
    let mut other = start(1, 1, 256);
    assert!(
        resolve(&mut other, &[live], &[])
            .try_recv()
            .expect("immediate response")["ok"][2]["invalid"]
            .is_string()
    );
    assert_eq!(
        resolve(&mut ev, &[live, expired], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[expired,false,{"error":format!("tool handle {expired} outside retention window")}]})
    );
    assert_eq!(
        resolve(&mut ev, &[live, rejected], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[rejected,false,{"error":"nested call capacity reached"}]})
    );
    ev.arrive(cancel, Some(json!({"result":1})), true);
    assert_eq!(
        resolve(&mut ev, &[cancel; 4097], &[])
            .try_recv()
            .expect("immediate response")["error"],
        "invalid resolver window"
    );
    assert_eq!(
        resolve(&mut ev, &[cancel; 4096], &[])
            .try_recv()
            .expect("immediate response"),
        json!({"ok":[cancel,false,{"result":1}]})
    );
    let parked = resolve(&mut ev, &[live], &[]);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    ev.arrive(live, Some(json!({"result":2})), true);
    assert_eq!(
        parked.try_recv().expect("immediate response"),
        json!({"ok":[live,false,{"result":2}]})
    );
}

#[test]
fn expiry_wins_over_noisy_progress_without_consuming_it() {
    let mut ev = start(1, 1, 256);
    let live = admit(&mut ev);
    let Admission::Rejected(expired) = ev.allocate(false, false, None).expect("first excess")
    else {
        panic!()
    };
    ev.allocate(false, false, None).expect("evict");
    ev.arrive(live, Some(json!({"update":1})), false);
    let first = resolve(&mut ev, &[expired], &[live])
        .try_recv()
        .expect("expiry");
    assert_eq!(first["ok"][0], expired);
    assert!(first["ok"][2]["error"].is_string());
    assert_eq!(
        resolve(&mut ev, &[], &[live]).try_recv().expect("progress"),
        json!({"ok":[live,true,{"update":1}]})
    );
}

#[test]
fn inventory_only_lists_live_and_retained_once() {
    let mut ev = start(3, 2, 256);
    let (a, b, c) = (admit(&mut ev), admit(&mut ev), admit(&mut ev));
    ev.arrive(c, Some(json!({"update":1})), false);
    ev.arrive(c, Some(json!({"result":2})), true);
    ev.arrive(b, Some(json!({"result":3})), true);
    assert_eq!(ev.pending_calls(), BTreeSet::from([a, b, c]));
    assert_eq!(
        resolve(&mut ev, &[], &[c]).try_recv().expect("progress"),
        json!({"ok":[c,true,{"update":1}]})
    );
    ev.arrive(a, Some(json!({"result":4})), true);
    assert_eq!(ev.pending_calls(), BTreeSet::from([a, b]));
    ev.idle();
    ev.handoff();
    assert_eq!(ev.pending_calls(), BTreeSet::from([a, b]));
    resolve(&mut ev, &[a], &[]).try_recv().expect("terminal");
    assert_eq!(ev.pending_calls(), BTreeSet::from([b]));
}

#[test]
fn parked_select_forgets_consumed_handles_even_after_expiry_history_spills() {
    let mut ev = start(4, 1, 100);
    let consumed = admit(&mut ev);
    let live = admit(&mut ev);
    ev.arrive(consumed, Some(json!({"result":0})), true);
    wait(&mut ev, consumed).try_recv().expect("consume");
    let parked = select(&mut ev, &[consumed, live]);
    for _ in 0..5 {
        let unrelated = admit(&mut ev);
        ev.arrive(unrelated, Some(json!({"result":1})), true);
        assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    }
    ev.arrive(live, Some(json!({"result":2})), true);
    assert_eq!(
        parked.try_recv().expect("ready"),
        json!({"ok":[live,{"result":2}]})
    );
}

#[test]
fn fresh_select_distinguishes_consumed_from_out_of_order_byte_eviction() {
    let mut ev = start(4, 4, 8 * 1024 * 1024);
    let consumed = admit(&mut ev);
    let slow = admit(&mut ev);
    let expired = admit(&mut ev);
    ev.arrive(consumed, Some(json!({"result":0})), true);
    wait(&mut ev, consumed).try_recv().expect("consume");
    for h in [expired, slow] {
        ev.arrive(h, Some(json!({"result":"\u{1}".repeat(1024*1024)})), true);
    }
    assert!(select(&mut ev, &[expired]).try_recv().expect("expired")["error"].is_string());
    assert_eq!(
        wait(&mut ev, consumed).try_recv().expect("consumed")["ok"]["error"],
        "tool result already consumed"
    );
    assert_eq!(
        select(&mut ev, &[consumed, slow])
            .try_recv()
            .expect("ready")["ok"][0],
        slow
    );
    assert_eq!(
        select(&mut ev, &[consumed, slow])
            .try_recv()
            .expect("drained"),
        json!({"ok":null})
    );
    for (entries, bytes) in [(0, 128), (2, 1)] {
        let mut disabled = start(1, entries, bytes);
        let id = admit(&mut disabled);
        disabled.arrive(id, Some(json!({"result":0})), true);
        assert!(select(&mut disabled, &[id]).try_recv().expect("expired")["error"].is_string());
    }
}

#[test]
fn group_commit_respects_cancellation_and_fifo_eviction_during_preview() {
    let mut ev = start(3, 2, 128);
    let a = admit(&mut ev);
    let b = admit(&mut ev);
    let c = admit(&mut ev);
    for h in [a, b] {
        let (tx, rx) = sync_channel(1);
        ev.peek(h, tx);
        ev.arrive(h, Some(json!({"result":h})), true);
        assert_eq!(
            rx.try_recv().expect("preview"),
            json!({"ok":[true,{"result":h}]})
        );
    }
    let pending = BTreeSet::from([a, b, c]);
    assert_eq!(ev.pending_calls(), pending);
    ev.cancel_wait();
    let (tx, rx) = sync_channel(1);
    ev.consume(vec![a, b], tx);
    assert_eq!(rx.try_recv().expect("cancel"), json!({"interrupt":true}));
    assert_eq!(ev.pending_calls(), pending);
    ev.handoff();
    let (tx, rx) = sync_channel(1);
    ev.consume(vec![a, 999], tx);
    assert!(rx.try_recv().expect("invalid")["error"].is_string());
    assert_eq!(ev.pending_calls(), pending);
    ev.arrive(c, Some(json!({"result":c})), true);
    assert_eq!(ev.pending_calls(), BTreeSet::from([b, c]));
    let (tx, rx) = sync_channel(1);
    ev.consume(vec![a, b], tx);
    assert_eq!(rx.try_recv().expect("commit"), json!({"ok":null}));
    assert_eq!(ev.pending_calls(), BTreeSet::from([c]));
    wait(&mut ev, c).try_recv().expect("unrelated");
    assert_eq!(ev.bytes, [0; 2]);
}

#[test]
fn recall_keeps_consumed_results_across_handoffs_until_entry_pressure() {
    let mut ev = start(8, 64, 4096);
    for id in 1..=64 {
        let h = admit(&mut ev);
        let value = json!({"result":id});
        ev.arrive(h, Some(value.clone()), true);
        assert_eq!(
            resolve(&mut ev, &[h], &[])
                .try_recv()
                .expect("terminal fixture")["ok"][2],
            value
        );
        ev.idle();
        assert!(ev.reclaimable());
        ev.handoff();
    }
    for id in 1..=64 {
        assert_eq!(ev.recall(id)["ok"], json!({"result":id}));
    }
    assert!(ev.pending_calls().is_empty());
    assert_eq!(
        resolve(&mut ev, &[1], &[])
            .try_recv()
            .expect("already consumed")["ok"][2],
        json!({"error":"tool result already consumed"})
    );

    // A new unread result makes room by dropping the oldest snapshot, even
    // though it was just recalled.
    assert_eq!(ev.recall(1)["ok"], json!({"result":1}));
    let h = admit(&mut ev);
    ev.arrive(h, Some(json!({"result":h})), true);
    assert_eq!(
        ev.recall(1)["error"],
        "tool handle 1 outside retention window"
    );
    for id in 2..=h {
        assert_eq!(ev.recall(id)["ok"], json!({"result":id}));
    }
    assert_eq!(ev.pending_calls(), BTreeSet::from([h]));
}

#[test]
fn recall_evicts_consumed_snapshots_before_unread_results_under_byte_pressure() {
    let value = json!({"result":"snapshot"});
    let budget = 3 * serde_json::to_vec(&value).expect("encode fixture").len();
    let mut ev = start(8, 8, budget);
    let [a, b, c, d, e, f] = std::array::from_fn(|_| admit(&mut ev));
    for h in [a, b, c] {
        ev.arrive(h, Some(value.clone()), true);
    }
    // Consume C first: eviction follows consumption order, not handle order.
    for h in [c, b] {
        resolve(&mut ev, &[h], &[])
            .try_recv()
            .expect("terminal fixture");
        assert_eq!(ev.recall(h)["ok"], value);
    }
    ev.arrive(d, Some(value.clone()), true);
    assert!(ev.recall(c)["error"].is_string());
    assert_eq!(ev.recall(b)["ok"], value);
    ev.arrive(e, Some(value.clone()), true);
    assert!(ev.recall(b)["error"].is_string());
    assert_eq!(ev.recall(a)["ok"], value);

    // Once there are no snapshots left, the oldest unread result gives way.
    ev.arrive(f, Some(value.clone()), true);
    assert!(ev.recall(a)["error"].is_string());
    assert_eq!(ev.pending_calls(), BTreeSet::from([d, e, f]));
    for h in [d, e, f] {
        assert_eq!(ev.recall(h)["ok"], value);
    }
}

#[test]
fn compact_log_flags_nonempty_shell_stderr() {
    let mut ev = start(1, 4, 4096);
    for (stderr, exit, truncated, valid_utf8) in [
        ("", 0, false, true),
        ("\n", 0, false, true),
        ("diagnostic", 7, true, false),
    ] {
        let Admission::Live(id) = ev
            .allocate(false, false, Some(("exec_command", Some("example"))))
            .expect("terminal fixture")
        else {
            panic!()
        };
        ev.arrive(
            id,
            Some(json!({"result":{
                "stderr":stderr,
                "shell_process_facts":{"reason":"exit","exit_code":exit},
                "truncated":truncated,
                "valid_utf8":valid_utf8,
            }})),
            true,
        );
    }
    assert_eq!(
        ev.footer(),
        "call-trace:\n1 exec_command ok\n2 exec_command ok stderr\n3 exec_command exit 7 truncated lossy stderr"
    );
}

#[test]
fn compact_log_keeps_errors_and_review_state_under_success_pressure() {
    let mut ev = start(1, 2, 1024);
    let mut call = |name: &str, event| {
        let Admission::Live(id) = ev
            .allocate(false, false, Some((name, None)))
            .expect("terminal fixture")
        else {
            panic!()
        };
        ev.arrive(id, Some(event), true);
    };
    call(
        "message",
        json!({"error":"delivery failed","details":"line\nbreak"}),
    );
    call(
        "message",
        json!({"result":{"status":"accepted_for_review","remote_delivery":"not_sent"}}),
    );
    call(
        "message",
        json!({"result":{"status":"accepted_for_review","intended_recipient_status":"pending_review","warning":"check"}}),
    );
    for _ in 0..600 {
        call("a", json!({"result":null}));
        call("b", json!({"result":null}));
    }
    let log = ev.footer();
    assert!(log.starts_with("call-trace:\n1 message err: delivery failed: line break\n2 message accepted_for_review not_sent\n3 message accepted_for_review pending_review warning: check recall before retry\n"));
    assert!(log.len() <= 2048 && log.ends_with(" omitted"));
    assert!(ev.footer().is_empty());
}

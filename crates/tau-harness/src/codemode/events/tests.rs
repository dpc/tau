use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

use super::*;

fn start(max_handles: usize, max_entries: usize, max_bytes: usize) -> Events {
    let mut events = Events::new(Limits {
        max_handles,
        max_entries,
        max_bytes,
    });
    events.handoff();
    events
}

fn select(events: &mut Events, handles: &[u64]) -> Receiver<Value> {
    let (tx, rx) = sync_channel(1);
    events.select(handles.to_vec(), tx);
    rx
}

fn read(events: &mut Events, handles: &[u64]) -> Value {
    select(events, handles).try_recv().expect("immediate reply")
}

#[test]
fn selects_across_sources_in_arrival_order_and_reclaims_drained_terminals() {
    let mut events = start(2, 6, 200);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    assert!(events.allocate().is_err());
    events.arrive(b, json!(10), false);
    events.arrive(a, json!(11), true);
    events.arrive(b, json!(12), true);
    assert_eq!(read(&mut events, &[a, b, a]), json!({"ok": [b, 10]}));
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": [a, 11]}));
    let c = events.allocate().expect("source admitted");
    assert!(c > b);
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": [b, 12]}));
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": null}));
    assert_eq!(read(&mut events, &[]), json!({"ok": null}));
}

#[test]
fn omissions_drop_unread_and_waiting_output_until_computation_resumes() {
    let mut events = start(3, 8, 200);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    let c = events.allocate().expect("source admitted");
    events.arrive(b, json!("before wait"), false);
    let parked = select(&mut events, &[a]);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    events.arrive(b, json!("during wait"), false);
    events.arrive(c, json!("terminated during wait"), true);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    events.arrive(a, json!("wake"), false);
    assert_eq!(
        parked.try_recv().expect("select reply"),
        json!({"ok": [a, "wake"]})
    );
    assert_eq!(read(&mut events, &[c]), json!({"ok": null}));
    events.arrive(b, json!("during computation"), true);
    assert_eq!(
        read(&mut events, &[b]),
        json!({"ok": [b, "during computation"]})
    );
}

#[test]
fn cancellation_neither_consumes_nor_applies_new_omissions() {
    let mut events = start(2, 8, 200);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    events.arrive(b, json!("omit me"), false);
    let parked = select(&mut events, &[a]);
    events.cancel_wait();
    assert_eq!(
        parked.try_recv().expect("select reply"),
        json!({"interrupt": true})
    );
    events.arrive(a, json!("after cancel"), true);
    events.arrive(b, json!("also after cancel"), true);
    assert_eq!(read(&mut events, &[b]), json!({"interrupt": true}));
    assert_eq!(read(&mut events, &[a]), json!({"interrupt": true}));

    events.handoff();
    assert_eq!(
        read(&mut events, &[a, b]),
        json!({"ok": [a, "after cancel"]})
    );
    assert_eq!(
        read(&mut events, &[a, b]),
        json!({"ok": [b, "also after cancel"]})
    );
}

#[test]
fn immediate_handoff_keeps_output_but_idle_discards_and_stops_buffering() {
    let mut events = start(2, 8, 200);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    events.arrive(a, json!("queued successor"), false);
    events.handoff();
    assert_eq!(
        read(&mut events, &[a, b]),
        json!({"ok": [a, "queued successor"]})
    );
    events.arrive(a, json!("drop at idle"), false);
    events.idle();
    events.arrive(a, json!("drop while idle"), false);
    events.arrive(b, json!("terminal while idle"), true);
    events.handoff();
    assert!(events.allocate().expect("source admitted") > b);
    assert_eq!(read(&mut events, &[b]), json!({"ok": null}));
    let parked = select(&mut events, &[a]);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    events.arrive(a, json!("future output"), true);
    assert_eq!(
        parked.try_recv().expect("select reply"),
        json!({"ok": [a, "future output"]})
    );
}

#[test]
fn entry_overflow_is_one_ordered_error_for_only_the_offending_source() {
    let mut events = start(2, 4, 1000);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    events.arrive(a, json!("drop on overflow"), false);
    events.arrive(b, json!("keep"), false);
    events.arrive(a, json!("overflow"), false);
    events.arrive(a, json!("ignore thereafter"), false);
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": [b, "keep"]}));
    assert_eq!(
        read(&mut events, &[a, b]),
        json!({"ok": [a, {"error": "event buffer overflow"}]})
    );
    assert_eq!(read(&mut events, &[a]), json!({"ok": null}));
    assert!(events.allocate().is_err());
    events.arrive(a, json!("ignore terminal response"), true);
    assert!(events.allocate().expect("source admitted") > b);
}

#[test]
fn exact_aggregate_json_bytes_include_marker_reservations() {
    // Compact JSON bytes of string "\\é" = 2 quotes + 2 escaped slash + 2
    // UTF-8.
    let mut events = start(2, 8, 2 * OVERFLOW_BYTES + 6);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    events.arrive(a, json!("\\é"), true);
    events.arrive(b, json!(0), true);
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": [a, "\\é"]}));
    assert_eq!(
        read(&mut events, &[a, b]),
        json!({"ok": [b, {"error": "event buffer overflow"}]})
    );
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": null}));
    assert!(events.allocate().expect("source admitted") > b);
    let mut no_marker_space = start(1, 1, OVERFLOW_BYTES - 1);
    assert!(no_marker_space.allocate().is_err());
}

#[test]
fn oversized_single_terminal_wakes_wait_and_releases_capacity_on_drain() {
    let mut events = start(1, 3, OVERFLOW_BYTES + 20);
    let a = events.allocate().expect("source admitted");
    let parked = select(&mut events, &[a]);
    events.arrive(a, json!("x".repeat(100_000)), true);
    assert_eq!(
        parked.try_recv().expect("select reply"),
        json!({"ok": [a, {"error": "event buffer overflow"}]})
    );
    assert_eq!(read(&mut events, &[a]), json!({"ok": null}));
    assert!(events.allocate().expect("source admitted") > a);
}

#[test]
fn omitted_and_idle_overflows_exhaust_without_retaining_markers() {
    let mut events = start(1, 1, OVERFLOW_BYTES);
    let a = events.allocate().expect("source admitted");
    events.arrive(a, json!(0), false);
    assert_eq!(read(&mut events, &[]), json!({"ok": null}));
    assert_eq!(read(&mut events, &[a]), json!({"ok": null}));
    events.arrive(a, json!(0), true);
    let b = events.allocate().expect("source admitted");
    events.arrive(b, json!(0), true);
    events.idle();
    events.handoff();
    assert!(events.allocate().expect("source admitted") > b);
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": null}));
}

#[test]
fn host_can_skip_projection_and_release_uninterested_tools() {
    let mut events = start(2, 6, 200);
    let a = events.allocate().expect("source admitted");
    let b = events.allocate().expect("source admitted");
    assert!(events.wants(a));
    assert!(events.wants(b));
    let parked = select(&mut events, &[a]);
    assert!(events.wants(a));
    assert!(!events.wants(b));
    events.overflow(b, true);
    assert_eq!(parked.try_recv(), Err(TryRecvError::Empty));
    events.overflow(a, false);
    assert_eq!(
        parked.try_recv().expect("select reply"),
        json!({"ok": [a, {"error": "event buffer overflow"}]})
    );
    assert!(!events.wants(a));
    assert_eq!(read(&mut events, &[a, b]), json!({"ok": null}));
    let c = events.allocate().expect("source admitted");
    events.idle();
    assert!(!events.wants(c));
    events.overflow(a, true);
    events.overflow(c, true);
    events.handoff();
    assert!(events.allocate().expect("source admitted") > c);
    assert!(events.allocate().is_ok());
}

#[test]
fn reclaimed_handles_stay_exhausted_without_id_reuse_or_wraparound() {
    let mut events = start(1, 2, 100);
    let mut last = 0;
    for _ in 0..100 {
        let handle = events.allocate().expect("source admitted");
        assert!(handle > last);
        events.arrive(handle, json!("result"), true);
        assert_eq!(
            read(&mut events, &[handle]),
            json!({"ok": [handle, "result"]})
        );
        assert_eq!(read(&mut events, &[handle]), json!({"ok": null}));
        last = handle;
    }
    assert_eq!(read(&mut events, &[1]), json!({"ok": null}));
    assert_eq!(
        read(&mut events, &[last + 1]),
        json!({"error": format!("unknown tool handle {}", last + 1)})
    );
    assert_eq!(
        read(&mut events, &[0]),
        json!({"error": "unknown tool handle 0"})
    );

    events.last_handle = u64::MAX - 1;
    let final_handle = events.allocate().expect("source admitted");
    assert_eq!(final_handle, u64::MAX);
    events.arrive(final_handle, json!(null), true);
    assert_eq!(
        read(&mut events, &[final_handle]),
        json!({"ok": [final_handle, null]})
    );
    assert_eq!(
        events.allocate(),
        Err("VM nested tool handle space exhausted")
    );
}

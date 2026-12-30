use std::sync::mpsc::sync_channel;

use serde_json::json;

use super::{bridge, events, process};

fn start_worker() -> process::Process {
    process::Process::start(&super::Worker {
        executable: super::test_executable(),
        argument: super::PYTHON_WORKER_ARG,
    })
    .expect("worker")
}

#[test]
fn process_recovery_selective_progress_and_terminal_custody() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 3,
        max_entries: 3,
        terminal_bytes: 1024,
        update_bytes: 1024,
    });
    ev.handoff();
    let start = host
        .feed(
            "a,b,c=tools.dir_lock(),tools.echo(),read()\n(a.handle,b.handle,c.handle)",
            |req, _| {
                let Request::AsyncCall { .. } = req else {
                    panic!()
                };
                let Admission::Live(h) = ev.allocate(false, false, None).expect("test exchange")
                else {
                    panic!()
                };
                Ok(json!({"ok":h}))
            },
        )
        .expect("test exchange");
    assert_eq!(start.result.expect("snippet"), "(1, 2, 3)");
    ev.idle();
    ev.arrive(1, Some(json!({"result":"lock"})), true);
    ev.handoff();
    let mut i = 0;
    let result = host
        .feed(
            r#"import asyncio
async def progress(f):
    events=[]
    async for item in updates(f):
        events.append(item["update"])
    return events,await f
await asyncio.gather(a,progress(b),progress(c))"#,
            |req, _| {
                let Request::Resolve { terminals, updates } = req else {
                    panic!()
                };
                let (tx, rx) = sync_channel(1);
                ev.resolve(terminals, updates, tx);
                // The first resolution recovers the retained lock result.
                if i == 1 {
                    assert!(ev.wants(2, false) && ev.wants(3, false));
                    ev.arrive(3, Some(json!({"update":null})), false);
                    ev.arrive(2, None, false);
                    ev.arrive(3, Some(json!({"result":42})), true);
                    ev.arrive(2, Some(json!({"result":43})), true);
                }
                i += 1;
                Ok(rx.try_recv().expect("immediate response"))
            },
        )
        .expect("test exchange");
    assert_eq!(
        result.result.expect("snippet"),
        "['lock', ([{'omitted': True}], 43), ([None], 42)]"
    );
    ev.idle();
    assert!(ev.reclaimable());
    let again = host
        .feed("(await c, await a, await b)", |_, _| panic!())
        .expect("test exchange");
    assert_eq!(again.result.expect("snippet"), "(42, 'lock', 43)");
}

#[test]
fn recall_uses_the_terminal_event_budget_across_feeds() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 2,
        max_entries: 2,
        terminal_bytes: 1024 * 1024,
        update_bytes: 1024,
    });
    ev.handoff();
    let initial = host
        .feed(
            "large = tools.echo()\ndense = tools.echo()\nlen(await large)",
            |req, _| match req {
                Request::AsyncCall { .. } => {
                    let Admission::Live(h) = ev.allocate(false, false, None).expect("admit") else {
                        panic!("expected a live handle");
                    };
                    Ok(json!({"ok":h}))
                }
                Request::Resolve { terminals, updates } => {
                    assert_eq!(terminals, [1]);
                    ev.arrive(1, Some(json!({"result":"x".repeat(300 * 1024)})), true);
                    let (tx, rx) = sync_channel(1);
                    ev.resolve(terminals, updates, tx);
                    Ok(rx.try_recv().expect("retained terminal"))
                }
                _ => panic!("unexpected callback"),
            },
        )
        .expect("await transport");
    assert_eq!(initial.result.expect("await result"), "307200");
    ev.idle();
    // The compact value fits retention and the event frame, but importing
    // its hundreds of thousands of nodes would exceed the VM memory budget.
    ev.arrive(2, Some(json!({"result":vec![0; 220_000]})), true);
    ev.handoff();
    let recalled = host
        .feed(
            r#"try:
    recall(dense.handle)
except MemoryError:
    print('memory limit')
recall(large.handle) == await large"#,
            |req, _| match req {
                Request::Recall { handle } => Ok(ev.recall(handle)),
                _ => panic!("unexpected callback"),
            },
        )
        .expect("recall transport");
    assert_eq!(recalled.printed, "memory limit\n");
    assert_eq!(recalled.result.expect("recall result"), "True");
    ev.idle();
    ev.handoff();
    let again = host
        .feed("len(recall(large.handle))", |req, _| match req {
            Request::Recall { handle } => Ok(ev.recall(handle)),
            _ => panic!("unexpected callback"),
        })
        .expect("reuse transport");
    assert_eq!(again.result.expect("reused VM"), "307200");
}

#[test]
fn orphan_inventory_recovers_inline_interruption_and_unread_rejected_call() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 1,
        max_entries: 3,
        terminal_bytes: 2048,
        update_bytes: 2048,
    });
    ev.handoff();
    let start = host
        .feed("await tools.dir_lock()", |req, _| match req {
            Request::AsyncCall { .. } => {
                let Admission::Live(h) = ev.allocate(false, false, None).expect("admit") else {
                    panic!()
                };
                Ok(json!({"ok":h}))
            }
            Request::Resolve { terminals, updates } => {
                let (tx, rx) = sync_channel(1);
                ev.resolve(terminals, updates, tx);
                ev.cancel_wait();
                Ok(rx.try_recv().expect("interrupt"))
            }
            _ => panic!(),
        })
        .expect("interrupt");
    assert!(
        start
            .result
            .expect_err("interrupt")
            .contains("KeyboardInterrupt")
    );
    ev.idle();
    assert!(!ev.reclaimable());
    ev.handoff();
    let mut recovered = false;
    let mut launched = 0;
    let result = host
        .feed(
            r#"import asyncio
saved=tools.echo()
a,b=pending_calls()
aliases=pending_calls()
r=await asyncio.gather(a,b,aliases[0],saved)
(a is aliases[0], b is saved, r[0], r[1].message, r[2],r[1] is r[3],pending_calls())"#,
            |req, _| match req {
                Request::AsyncCall { name, .. } => {
                    assert_eq!(name, "echo");
                    launched += 1;
                    let Admission::Rejected(h) = ev.allocate(false, false, None).expect("capacity")
                    else {
                        panic!()
                    };
                    Ok(json!({"ok":h}))
                }
                Request::PendingCalls => Ok(json!({"ok":ev.pending_calls()})),
                Request::Resolve { terminals, updates } => {
                    let (tx, rx) = sync_channel(1);
                    ev.resolve(terminals, updates, tx);
                    if !recovered {
                        ev.arrive(1, Some(json!({"result":"acquired"})), true);
                        recovered = true;
                    }
                    Ok(rx.try_recv().expect("terminal"))
                }
                _ => panic!(),
            },
        )
        .expect("recovery");
    assert_eq!(
        result.result.expect("recovered"),
        "(True, True, 'acquired', 'nested call capacity reached', 'acquired', True, [])"
    );
    assert_eq!(launched, 1);
    ev.idle();
    assert!(ev.reclaimable());
}

#[test]
fn terminal_work_can_start_while_progress_handler_is_suspended() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 3,
        max_entries: 3,
        terminal_bytes: 1024,
        update_bytes: 1024,
    });
    ev.handoff();
    let mut calls = Vec::new();
    let outcome = host
        .feed(
            r#"import asyncio
async def reader(f):
    async for event in updates(f):
        return await tools.enrich(sample=event["update"])
async def terminal_path(f):
    return await tools.seal(export=await f)
f = tools.export()
await asyncio.gather(reader(f), terminal_path(f))"#,
            |req, _| match req {
                Request::AsyncCall { name, .. } => {
                    let Admission::Live(h) = ev.allocate(false, false, None).expect("admit") else {
                        panic!()
                    };
                    calls.push(name);
                    Ok(json!({"ok":h}))
                }
                Request::Resolve { terminals, updates } => {
                    let (tx, rx) = sync_channel(1);
                    ev.resolve(terminals, updates, tx);
                    match calls.len() {
                        1 => ev.arrive(1, Some(json!({"update":"sample"})), false),
                        2 => ev.arrive(1, Some(json!({"result":"export"})), true),
                        3 => {
                            // Enrichment can only finish once sealing has
                            // started.
                            ev.arrive(3, Some(json!({"result":"sealed"})), true);
                            ev.arrive(2, Some(json!({"result":"enriched"})), true);
                        }
                        _ => panic!(),
                    }
                    Ok(rx.try_recv().expect("one branch must advance"))
                }
                _ => panic!(),
            },
        )
        .expect("test exchange");
    assert_eq!(calls, ["export", "enrich", "seal"]);
    assert_eq!(outcome.result.expect("snippet"), "['enriched', 'sealed']");
    ev.idle();
    assert!(ev.reclaimable());
}

#[test]
fn disabled_policy_never_resolves_workers_and_missing_capability_has_no_fallback() {
    let disabled = super::Runtime::with_resolver(
        &super::Codemode::Disabled.into(),
        Some(|| panic!("disabled integration")),
    );
    assert!(disabled.workers.is_empty());
    let unavailable = super::Runtime::with_resolver(&super::Codemode::ExecOnly.into(), None);
    assert!(unavailable.workers.is_empty());
}

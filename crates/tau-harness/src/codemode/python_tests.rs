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
            "a,b,c=tools.dir_lock(),tools.echo(),read()\nprint((a.handle,b.handle,c.handle), end='')",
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
    assert_eq!(start.printed, "(1, 2, 3)");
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
print(await asyncio.gather(a,progress(b),progress(c)), end='')"#,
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
        result.printed,
        "['lock', ([{'omitted': True}], 43), ([None], 42)]"
    );
    ev.idle();
    assert!(ev.reclaimable());
    let again = host
        .feed(
            "print((await c, await a, await b), end='')",
            |_, _| panic!(),
        )
        .expect("test exchange");
    assert_eq!(again.printed, "(42, 'lock', 43)");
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
            "large = tools.echo()\ndense = tools.echo()\nprint(len(await large), end='')",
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
    assert_eq!(initial.printed, "307200");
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
print(recall(large.handle) == await large, end='')"#,
            |req, _| match req {
                Request::Recall { handle } => Ok(ev.recall(handle)),
                _ => panic!("unexpected callback"),
            },
        )
        .expect("recall transport");
    assert_eq!(recalled.printed, "memory limit\nTrue");
    ev.idle();
    ev.handoff();
    let again = host
        .feed(
            "print(len(recall(large.handle)), end='')",
            |req, _| match req {
                Request::Recall { handle } => Ok(ev.recall(handle)),
                _ => panic!("unexpected callback"),
            },
        )
        .expect("reuse transport");
    assert_eq!(again.printed, "307200");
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
print((a is aliases[0], b is saved, r[0], r[1].message, r[2],r[1] is r[3],pending_calls()), end='')"#,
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
        result.printed,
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
print(await asyncio.gather(reader(f), terminal_path(f)), end='')"#,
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
    assert_eq!(outcome.printed, "['enriched', 'sealed']");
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

#[test]
fn formatter_handles_tagged_shell_dicts_across_await_and_recall() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 2,
        max_entries: 2,
        terminal_bytes: 4096,
        update_bytes: 1024,
    });
    let event = json!({"result":{
        "body":"\u{1b}\u{202e}ok\n", "stdout":"\u{1b}\u{202e}ok\nraw", "stderr":"",
        "shell_process_facts":{"reason":"timeout","signal":9},
        "truncated":true, "valid_utf8":false,
        "output_retention":{"omission":{"rendered_bytes_omitted":null},
            "saved":{"available":{"path":"/tmp/example","complete_rendering":false}}}
    }});
    ev.handoff();
    let first = host
        .feed(
            r#"f = tools.alt()
r = await f
assert r is await f
assert print(r) is None
assert r.__tau_tool_name == 'alt' and r.__tau_tool_fmt_kind == 'shell'
assert r.stdout.endswith('raw') and '__tau_tool' not in json.dumps(r)
other = await tools.echo()
assert other == r and other.__tau_tool_fmt_kind == 'default'
print(other)
r['stdout'] = 'changed'
r
"#,
            |req, _| match req {
                Request::AsyncCall { name, .. } => {
                    let Admission::Live(id) = ev
                        .allocate(
                            false,
                            false,
                            Some((
                                &name,
                                (name == "alt").then_some("echo αβγδεζηθικλμνξοπρστυφχψω:done"),
                            )),
                        )
                        .expect("admit")
                    else {
                        panic!()
                    };
                    ev.arrive(id, Some(event.clone()), true);
                    Ok(json!({"ok":id}))
                }
                Request::Resolve { terminals, updates } => {
                    let (tx, rx) = sync_channel(1);
                    ev.resolve(terminals, updates, tx);
                    Ok(rx.try_recv().expect("ready"))
                }
                _ => panic!(),
            },
        )
        .expect("worker");
    assert_eq!(first.result.expect("snippet"), "");
    let status = "1 alt: echo αβγδεζηθικλ…οπρστυφχψω:done\ntermination_reason: timeout\nsignal: 9\nstreams_truncated: true (check body for additional lines)\nvalid_utf8: false\nordered_body_incomplete: true\nsaved_output_path: /tmp/example\nsaved_output_truncated: true";
    let original = format!("{status}\n\n\\x1b\\u{{202e}}ok\nraw");
    assert!(
        first.printed.starts_with(&format!("{original}\n{{")),
        "{}",
        first.printed
    );
    assert!(first.printed.contains("'stdout':"));
    ev.idle();
    ev.handoff();
    let second = host
        .feed("print(r, recall(f.handle), sep=' / ')", |req, _| {
            let Request::Recall { handle } = req else {
                panic!()
            };
            Ok(ev.recall(handle))
        })
        .expect("worker");
    assert_eq!(second.result.expect("snippet"), "");
    assert_eq!(
        second.printed,
        format!("{status}\n\nchanged / {original}\n")
    );
}

#[test]
fn formatter_displays_gather_in_input_order_and_keeps_the_same_objects() {
    use bridge::Request;
    use events::{Admission, Events, Limits};
    let mut host = start_worker();
    let mut ev = Events::new(Limits {
        max_handles: 2,
        max_entries: 2,
        terminal_bytes: 4096,
        update_bytes: 1024,
    });
    ev.handoff();
    let code = r#"a, b = tools.first(), tools.second()
rows = await asyncio.gather(a, b)
assert print(rows) is None
assert rows[0] is await a and rows[1] is await b
assert rows[0].__tau_tool_name == 'first' and rows[1].__tau_tool_fmt_kind == 'shell'
assert rows[1].stdout == 'head\nmiddle\ntail\n'
import io
buffer = io.StringIO()
assert print(rows, file=buffer, end='!') is None
assert buffer.getvalue() == str(rows) + '!'
"#;
    let outcome = host.feed(code, |req, _| match req {
        Request::AsyncCall { name, .. } => {
            let Admission::Live(id) = ev.allocate(false, false, Some((&name, Some("run")))).expect("admit") else { panic!() };
            Ok(json!({"ok":id}))
        }
        Request::Resolve { terminals, updates } => {
            let (tx, rx) = sync_channel(1);
            ev.resolve(terminals, updates, tx);
            if ev.wants(2, true) {
                ev.arrive(2, Some(json!({"result":{
                    "body":"head\n...\ntail", "stdout":"head\nmiddle\ntail\n", "stderr":"error\u{1b}\n",
                    "shell_process_facts":{"reason":"exit","exit_code":7},
                    "truncated":false,"valid_utf8":true,"output_retention":{"omission":{}}
                }})),true);
            } else {
                ev.arrive(1, Some(json!({"result":{
                    "body":"one [no_nl]\ntwo\nthree","stdout":"onethree\n","stderr":"two\n",
                    "shell_process_facts":{"reason":"exit","exit_code":0},
                    "truncated":false,"valid_utf8":true
                }})),true);
            }
            Ok(rx.try_recv().expect("ready"))
        }
        _ => panic!(),
    }).expect("worker");
    assert_eq!(outcome.result.expect("snippet"), "");
    let first = "1 first: run\nexit: 0\n\none [no_nl]\ntwo\nthree";
    assert_eq!(
        outcome.printed,
        format!(
            "{first}\n\n2 second: run\nexit: 7\nordered_body_incomplete: true\noutput: grouped stderr then stdout; stdout starts at payload line 2\n\nerror\\x1b\nhead\nmiddle\ntail\n"
        )
    );
    let mixed = host
        .feed(
            "mixed = [rows[0], 42]\nprint(mixed)\nprint(str(mixed))",
            |_, _| panic!(),
        )
        .expect("worker");
    assert_eq!(mixed.result.expect("mixed list"), "");
    let (display, raw) = mixed
        .printed
        .trim_end()
        .split_once('\n')
        .expect("two lists");
    assert_eq!(display, raw);
    let large = host
        .feed(
            "rows[0]['stdout'] = 'a' * 100000 + 'END'\nprint(rows[0])",
            |_, _| panic!(),
        )
        .expect("worker");
    assert_eq!(large.result.expect("snippet"), "");
    assert!(large.printed.starts_with("Print truncated ("));
    assert!(large.printed.contains("\n\ntwo\naaaaa"));
    let blank = host
        .feed(
            r#"rows[0]['stdout'] = '\n'
print(rows[0])
rows[0]['stderr'] = ''
print(rows[0])"#,
            |_, _| panic!(),
        )
        .expect("worker");
    assert_eq!(blank.result.expect("blank record"), "");
    assert_eq!(
        blank.printed,
        "1 first: run\nexit: 0\noutput: grouped stderr then stdout; stdout starts at payload line 2\n\ntwo\n\n1 first: run\nexit: 0\n\n\n\n"
    );
    let saved = host
        .feed(
            r#"assert _tau_last_print.endswith('aEND\n')
assert _tau_last_print.count('a' * 100000) == 1"#,
            |_, _| panic!(),
        )
        .expect("worker");
    assert_eq!(saved.result.expect("saved full formatted output"), "");
}

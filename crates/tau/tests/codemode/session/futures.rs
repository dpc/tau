use super::{Session, Value, json};

pub(super) fn call(s: &mut Session, name: &str, h: u64) {
    s.exchange(
        json!({"op":"async_call","namespace":"functions","name":name,"arguments":{}}),
        json!({"ok":h}),
    );
}

pub(super) fn resolve(
    s: &mut Session,
    terminals: &[u64],
    updates: &[u64],
    handle: u64,
    update: bool,
    event: Value,
) {
    let frame = s.recv();
    assert_eq!(frame["host"]["op"], "resolve", "{frame}");
    for (key, expected) in [("terminals", terminals), ("updates", updates)] {
        let mut got: Vec<u64> =
            serde_json::from_value(frame["host"][key].clone()).expect("test exchange");
        got.sort();
        assert_eq!(got, expected, "{frame}");
    }
    s.reply(&json!({"ok":[handle,update]}));
    s.reply(&json!({"ok":event}));
}

#[test]
fn multiple_readers_and_terminal_only_sibling() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
a,b,c=read(),tools.echo(),tools.echo()
r = await asyncio.gather(a,next_update(b.handle),next_update(c.handle),b,c)
print((r[0], r[1], r[2], r[3].cancelled, r[4].details), end='')"#,
    );
    call(&mut s, "read", 1);
    call(&mut s, "echo", 2);
    call(&mut s, "echo", 3);
    resolve(
        &mut s,
        &[1, 2, 3],
        &[2, 3],
        3,
        true,
        json!({"update":"progress"}),
    );
    resolve(&mut s, &[1, 2, 3], &[2], 1, false, json!({"result":42}));
    resolve(&mut s, &[2, 3], &[2], 2, true, Value::Null);
    resolve(&mut s, &[2, 3], &[], 2, false, json!({"cancelled":true}));
    resolve(
        &mut s,
        &[3],
        &[],
        3,
        false,
        json!({"error":"failed","details":9}),
    );
    assert_eq!(
        s.recv(),
        json!({"printed":"(42, None, {'update': 'progress'}, True, 9)","result":{"Ok":""}})
    );
}

#[test]
fn first_completed_detaches_raw_update_before_terminal_await() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
f,b = tools.echo(),tools.echo()
u = next_update(f.handle)
done,pending = await asyncio.wait([u,b],return_when=asyncio.FIRST_COMPLETED)
print((b in done, u in pending, await f), end='')"#,
    );
    call(&mut s, "echo", 1);
    call(&mut s, "echo", 2);
    resolve(&mut s, &[2], &[1], 2, false, json!({"result":7}));
    resolve(&mut s, &[1], &[], 1, false, json!({"result":8}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(True, True, 8)","result":{"Ok":""}})
    );
}

#[test]
fn oversize_only_settles_selected_id() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
a,b = tools.echo(),tools.echo()
r=await asyncio.gather(a,b,return_exceptions=True)
print((r[0], isinstance(r[1], MemoryError)), end='')"#,
    );
    call(&mut s, "echo", 10);
    call(&mut s, "echo", 11);
    resolve(
        &mut s,
        &[10, 11],
        &[],
        11,
        false,
        json!({"result":vec![0;150000]}),
    );
    resolve(&mut s, &[10], &[], 10, false, json!({"result":"intact"}));
    assert_eq!(
        s.recv(),
        json!({"printed":"('intact', True)","result":{"Ok":""}})
    );
    s.send("print(42, end='')");
    assert_eq!(s.recv(), json!({"printed":"42","result":{"Ok":""}}));
}

#[test]
fn bindings_recheck_grants_and_no_old_python_helpers() {
    let mut s = Session::start();
    s.send("f=tools.echo\ng=import_tool('functions','_secret')\nb=read");
    for n in ["echo", "_secret", "read"] {
        s.exchange(
            json!({"op":"import","namespace":"functions","name":n}),
            json!({"ok":true}),
        );
    }
    assert_eq!(s.recv(), json!({"printed":"","result":{"Ok":""}}));
    for (code, name) in [
        ("f()", "echo"),
        ("g()", "_secret"),
        ("b()", "read"),
        ("read()", "read"),
        ("tools.echo()", "echo"),
    ] {
        s.send(code);
        s.exchange(
            json!({"op":"async_call","namespace":"functions","name":name,"arguments":{}}),
            json!({"error":"revoked"}),
        );
        let out = s.recv();
        assert!(
            out["result"]["Err"]
                .as_str()
                .expect("message")
                .contains("revoked"),
            "{out}"
        );
    }
    for code in ["signature", "signature(f)", "wait(1)", "select([1])"] {
        s.send(code);
        assert!(
            s.recv()["result"]["Err"]
                .as_str()
                .expect("message")
                .contains("NameError")
        );
    }
}

#[test]
fn saved_live_and_evicted_after_failed_feed() {
    let mut s = Session::start();
    s.send("old=tools.echo()\nraise RuntimeError('stop')");
    call(&mut s, "echo", u64::MAX);
    assert!(s.recv()["result"]["Err"].is_string());
    s.send("import asyncio\nfresh=tools.echo()\nr=await asyncio.gather(old,fresh)\nprint((old.handle, isinstance(r[0],ToolError),r[0].message,r[1]), end='')");
    call(&mut s, "echo", 1);
    resolve(
        &mut s,
        &[1, u64::MAX],
        &[],
        u64::MAX,
        false,
        json!({"error":"expired"}),
    );
    resolve(&mut s, &[1], &[], 1, false, json!({"result":42}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(18446744073709551615, True, 'expired', 42)","result":{"Ok":""}})
    );
}

#[test]
fn unknown_update_is_per_await_and_cancel_uses_local_handle() {
    let mut s = Session::start();
    s.send("a=tools.echo()\ntry:\n    await next_update(999)\nexcept ValueError:\n    r=await tools.cancel(handle=a.handle)\nprint((r,(await a).cancelled), end='')");
    call(&mut s, "echo", 7);
    resolve(
        &mut s,
        &[],
        &[999],
        999,
        true,
        json!({"invalid":"unknown tool handle 999"}),
    );
    s.exchange(
        json!({"op":"async_call","namespace":"functions","name":"cancel","arguments":{"handle":7}}),
        json!({"ok":8}),
    );
    resolve(&mut s, &[8], &[], 8, false, json!({"result":"sent"}));
    resolve(&mut s, &[7], &[], 7, false, json!({"cancelled":true}));
    assert_eq!(
        s.recv(),
        json!({"printed":"('sent', True)","result":{"Ok":""}})
    );
}

#[test]
fn full_interest_boundary_and_cancel_slot() {
    let mut s = Session::start();
    s.send("import asyncio\nitems=[next_update(i) for i in range(1,1026)]\nprint(len(await asyncio.gather(*items)), end='')");
    let mut n = 1025;
    loop {
        let frame = s.recv();
        if n == 0 {
            assert_eq!(frame, json!({"printed":"1025","result":{"Ok":""}}));
            break;
        }
        assert_eq!(frame["host"]["op"], "resolve", "{n}: {frame}");
        assert_eq!(
            frame["host"]["updates"]
                .as_array()
                .expect("test exchange")
                .len(),
            n
        );
        s.reply(&json!({"ok":[n,true]}));
        s.reply(&json!({"ok":null}));
        n -= 1;
    }
}

#[test]
fn oversubscribed_interest_never_overflows_a_frame() {
    let mut s = Session::start();
    s.send("import asyncio\nitems=[next_update(i) for i in range(1,4098)]\nawait asyncio.gather(*items)");
    let first = s.recv();
    let updates = first["host"]["updates"]
        .as_array()
        .expect("resolver window");
    assert_eq!(updates.len(), 4096);
    s.reply(&json!({"ok":[updates[0],true]}));
    s.reply(&json!({"ok":{"invalid":"unknown handle"}}));
    assert!(
        s.recv()["result"]["Err"]
            .as_str()
            .expect("unknown handle")
            .contains("ValueError")
    );
    s.send("print(42, end='')");
    assert_eq!(s.recv(), json!({"printed":"42","result":{"Ok":""}}));
}

#[test]
fn interrupted_direct_await_recovers_late_lock_once() {
    let mut s = Session::start();
    s.send("locked=tools.dir_lock()\ntry:\n    await locked\nfinally:\n    cleaned=True");
    call(&mut s, "dir_lock", 3);
    s.exchange(
        json!({"op":"resolve","terminals":[3],"updates":[]}),
        json!({"interrupt":true}),
    );
    let out = s.recv();
    assert!(
        out["result"]["Err"]
            .as_str()
            .expect("interrupted")
            .contains("KeyboardInterrupt"),
        "{out}"
    );
    s.send("print((cleaned, await locked, await locked), end='')");
    resolve(&mut s, &[3], &[], 3, false, json!({"result":"acquired"}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(True, 'acquired', 'acquired')","result":{"Ok":""}})
    );
}

#[test]
fn interrupt_resolver_or_callback_unwinds_then_recovers_without_launch() {
    for media in [false, true] {
        let mut s = Session::start();
        let code = r#"import asyncio
a,b=tools.echo(),tools.echo()
seen=[]
async def helper(f):
    try:
        if MEDIA and f.handle == 2:
            print_image("000000000000000000000000")
        await f
    finally:
        seen.append(f.handle)
try:
    await asyncio.gather(helper(a),helper(b),return_exceptions=True)
finally:
    seen.append(0)"#
            .replace("MEDIA", if media { "True" } else { "False" });
        s.send(&code);
        call(&mut s, "echo", 1);
        call(&mut s, "echo", 2);
        let req = s.recv();
        assert_eq!(
            req["host"]["op"],
            if media { "print_image" } else { "resolve" },
            "{req}"
        );
        s.reply(&json!({"interrupt":true}));
        let out = s.recv();
        assert!(
            out["result"]["Err"]
                .as_str()
                .expect("interrupted")
                .contains("KeyboardInterrupt"),
            "{out}"
        );
        s.send("print((sorted(seen),seen[-1],await asyncio.gather(a,b)), end='')");
        resolve(&mut s, &[1, 2], &[], 2, false, json!({"result":20}));
        resolve(&mut s, &[1], &[], 1, false, json!({"result":10}));
        assert_eq!(
            s.recv(),
            json!({"printed":"([0, 1, 2], 0, [10, 20])","result":{"Ok":""}})
        );
    }
}

#[test]
fn first_completed_progress_keeps_sibling_and_terminals() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
a,b=tools.echo(),tools.echo()
x,y=[asyncio.create_task(next_update(f.handle)) for f in [a,b]]
done,pending=await asyncio.wait([x,y],return_when=asyncio.FIRST_COMPLETED)
print((len(done),len(pending),await y,await x,await asyncio.gather(a,b)), end='')"#,
    );
    call(&mut s, "echo", 11);
    call(&mut s, "echo", 12);
    resolve(&mut s, &[], &[11, 12], 12, true, json!({"update":2}));
    resolve(&mut s, &[], &[11], 11, true, json!({"update":1}));
    resolve(&mut s, &[11, 12], &[], 11, false, json!({"result":"first"}));
    resolve(&mut s, &[12], &[], 12, false, json!({"result":"second"}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(1, 1, {'update': 2}, {'update': 1}, ['first', 'second'])","result":{"Ok":""}})
    );
}

#[test]
fn inventory_canonical_across_feeds_excludes_progress_and_survives_lookup() {
    let mut s = Session::start();
    s.send("a=read()\nu=next_update(a.handle)");
    call(&mut s, "read", 1);
    assert_eq!(s.recv(), json!({"printed":"","result":{"Ok":""}}));
    s.send("b=pending_calls()[0]\nprint((b is a, b is u, await u, await b, await a), end='')");
    s.exchange(json!({"op":"pending_calls"}), json!({"ok":[1]}));
    resolve(&mut s, &[], &[1], 1, true, json!({"update":"hello"}));
    resolve(&mut s, &[1], &[], 1, false, json!({"result":"done"}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(True, False, {'update': 'hello'}, 'done', 'done')","result":{"Ok":""}})
    );
    s.send("pending_calls('not a VM selector')");
    assert!(
        s.recv()["result"]["Err"]
            .as_str()
            .expect("invalid")
            .contains("TypeError")
    );
}

#[test]
fn maximal_inventory_is_bounded_sorted_and_lazy() {
    let mut s = Session::start();
    let ids: Vec<_> = (u64::MAX - 2048..=u64::MAX).collect();
    s.send("fs=pending_calls()\nprint((len(fs),fs[-1].handle), end='')");
    s.exchange(json!({"op":"pending_calls"}), json!({"ok":ids}));
    assert_eq!(
        s.recv(),
        json!({"printed":"(2049, 18446744073709551615)","result":{"Ok":""}})
    );
    s.send("print(await fs[2048], end='')");
    resolve(
        &mut s,
        &[u64::MAX],
        &[],
        u64::MAX,
        false,
        json!({"result":"final"}),
    );
    assert_eq!(s.recv(), json!({"printed":"final","result":{"Ok":""}}));
}

#[test]
fn failed_gather_releases_raw_sibling_without_breaking_shared_task() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
async def fail():
    raise ValueError('oops')
async def read_task(task):
    return await task
a,b=tools.echo(),tools.echo()
shared=asyncio.create_task(a)
try:
    await asyncio.gather(shared,b,fail())
except ValueError:
    pass
else:
    assert False
print(await asyncio.gather(read_task(shared),b,read_task(shared)), end='')"#,
    );
    call(&mut s, "echo", 1);
    call(&mut s, "echo", 2);
    resolve(&mut s, &[1, 2], &[], 2, false, json!({"result":20}));
    resolve(&mut s, &[1], &[], 1, false, json!({"result":10}));
    assert_eq!(
        s.recv(),
        json!({"printed":"[10, 20, 10]","result":{"Ok":""}})
    );
}

#[test]
fn expired_task_cannot_consume_a_fresh_operation() {
    let mut s = Session::start();
    s.send("import asyncio\na=tools.echo()\ntask=asyncio.create_task(a)");
    call(&mut s, "echo", 1);
    assert_eq!(s.recv(), json!({"printed":"","result":{"Ok":""}}));
    s.send(
        r#"b=tools.echo()
try:
    await asyncio.gather(b,task)
except RuntimeError as exc:
    assert 'expired' in str(exc)
else:
    assert False
print(await asyncio.gather(a,b), end='')"#,
    );
    call(&mut s, "echo", 2);
    resolve(&mut s, &[1, 2], &[], 1, false, json!({"result":10}));
    resolve(&mut s, &[2], &[], 2, false, json!({"result":20}));
    assert_eq!(s.recv(), json!({"printed":"[10, 20]","result":{"Ok":""}}));
}

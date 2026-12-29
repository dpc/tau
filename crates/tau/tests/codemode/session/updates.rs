use super::futures::{call, resolve};
use super::{Session, Value, json};

fn update(s: &mut Session, h: u64, event: Value) {
    resolve(s, &[], &[h], h, true, event);
}

fn terminal(s: &mut Session, h: u64, value: Value) {
    resolve(s, &[h], &[], h, false, json!({"result":value}));
}

#[test]
fn stream_distinguishes_null_update_from_eof_and_keeps_terminal_separate() {
    let mut s = Session::start();
    s.send(
        r#"f = tools.echo()
stream = updates(f)
items = []
async for event in stream:
    items.append(event)
else:
    items.append('ended')
async for event in stream:
    items.append('unexpected')
(items, await f)"#,
    );
    call(&mut s, "echo", 1);
    update(&mut s, 1, json!({"update":null}));
    update(&mut s, 1, json!({"update":{"omitted":true}}));
    update(&mut s, 1, Value::Null);
    terminal(&mut s, 1, json!(7));
    assert_eq!(
        s.recv()["result"],
        json!({"Ok":"([{'update': None}, {'update': {'omitted': True}}, 'ended'], 7)"})
    );

    s.send(
        r#"f = tools.echo()
async for event in updates(f):
    raise AssertionError('unexpected update')
await f"#,
    );
    call(&mut s, "echo", 2);
    update(&mut s, 2, Value::Null);
    terminal(&mut s, 2, json!(8));
    assert_eq!(s.recv()["result"], json!({"Ok":"8"}));
}

#[test]
fn stream_can_chain_another_tool_and_break_then_await() {
    let mut s = Session::start();
    s.send(
        r#"import asyncio
async def chain(f):
    async for event in updates(f):
        g = tools.echo()
        async for nested in updates(g):
            return (event['update'], nested['update'], await g)
f = tools.echo()
item = await asyncio.create_task(chain(f))
(item, await f)"#,
    );
    call(&mut s, "echo", 1);
    update(&mut s, 1, json!({"update":"outer"}));
    call(&mut s, "echo", 2);
    update(&mut s, 2, json!({"update":"inner"}));
    terminal(&mut s, 2, json!(2));
    terminal(&mut s, 1, json!(1));
    assert_eq!(
        s.recv()["result"],
        json!({"Ok":"(('outer', 'inner', 2), 1)"})
    );

    s.send(
        r#"f = tools.echo()
async for event in updates(f):
    break
(event['update'], await f)"#,
    );
    call(&mut s, "echo", 3);
    update(&mut s, 3, json!({"update":"break"}));
    terminal(&mut s, 3, json!(3));
    assert_eq!(s.recv()["result"], json!({"Ok":"('break', 3)"}));
}

#[test]
fn oversized_update_leaves_stream_and_terminal_readable() {
    let mut s = Session::start();
    s.send(
        r#"f = tools.echo()
stream = updates(f)
items = []
try:
    await stream.__anext__()
except MemoryError:
    items.append('oversize')
async for event in stream:
    items.append(event['update'])
(items, await f)"#,
    );
    call(&mut s, "echo", 1);
    // Exercise the worker's ReplyBudget beyond the harness's normal progress
    // cap.
    update(&mut s, 1, json!({"update":vec![0;150000]}));
    update(&mut s, 1, json!({"update":9}));
    update(&mut s, 1, Value::Null);
    terminal(&mut s, 1, json!(10));
    assert_eq!(s.recv()["result"], json!({"Ok":"(['oversize', 9], 10)"}));
}

#[test]
fn interrupted_stream_does_not_retire_its_tool_future() {
    let mut s = Session::start();
    s.send(
        r#"f = tools.echo()
try:
    async for event in updates(f):
        pass
except KeyboardInterrupt:
    print('interrupted')"#,
    );
    call(&mut s, "echo", 1);
    s.exchange(
        json!({"op":"resolve","terminals":[],"updates":[1]}),
        json!({"interrupt":true}),
    );
    assert_eq!(
        s.recv(),
        json!({"printed":"interrupted\n","result":{"Ok":"None"}})
    );

    s.send("await f");
    terminal(&mut s, 1, json!(42));
    assert_eq!(s.recv()["result"], json!({"Ok":"42"}));
}

#[test]
fn single_update_and_iterator_have_distinct_interfaces() {
    let mut s = Session::start();
    s.send(
        r#"f = tools.echo()
async for event in next_update(f.handle):
    pass"#,
    );
    call(&mut s, "echo", 1);
    let bad = s.recv();
    let err = bad["result"]["Err"].as_str().expect("type error");
    assert!(
        err.contains("TypeError") && err.contains("__aiter__"),
        "{bad}"
    );

    s.send("updates(f, timeout=1)");
    let bad = s.recv();
    let err = bad["result"]["Err"].as_str().expect("type error");
    assert!(
        err.contains("TypeError") && err.contains("timeout"),
        "{bad}"
    );

    s.send("(await next_update(f.handle), await next_update(f.handle), await f)");
    update(&mut s, 1, json!({"update":5}));
    update(&mut s, 1, Value::Null);
    terminal(&mut s, 1, json!(6));
    assert_eq!(s.recv()["result"], json!({"Ok":"({'update': 5}, None, 6)"}));
}

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::Session;
const WORKER: &str = tau_harness::PYTHON_WORKER_ARG;

/// Run frames through the production child, including its allocator and limits.
fn run(snippets: &[&str]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tau"))
        .arg(WORKER)
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start worker");
    let mut input = child.stdin.take().expect("input pipe");
    for source in snippets {
        input
            .write_all(&(source.len() as u32).to_be_bytes())
            .expect("frame header");
        input.write_all(source.as_bytes()).expect("source");
    }
    drop(input);
    let out = child.wait_with_output().expect("join worker");
    assert!(out.status.success(), "{:?}", out.status);
    let mut bytes = out.stdout.as_slice();
    let mut replies = Vec::new();
    while !bytes.is_empty() {
        let size = u32::from_be_bytes(bytes[..4].try_into().expect("frame header")) as usize;
        replies.push(ciborium::from_reader(&bytes[4..4 + size]).expect("framed outcome"));
        bytes = &bytes[4 + size..];
    }
    replies
}

#[test]
fn fresh_python_vm_preimports_common_modules() {
    let replies = run(&[
        r#"async def extract(text):
    return int(re.search(r"\d+", json.loads(text)["id"]).group())

print(await asyncio.gather(extract('{"id":"job-17"}'), extract('{"id":"job-42"}')), end='')"#,
        r#"import asyncio as a
import json as j
import re as r
print(a is asyncio and j is json and r is re, end='')"#,
    ]);
    assert_eq!(replies[0], json!({"printed":"[17, 42]","result":{"Ok":""}}));
    assert_eq!(replies[1], json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn next_stops_at_the_first_matching_row() {
    let replies = run(&[
        "rows = [{'id': 1}, {'id': 2}, {}]\nprint(next(row for row in rows if row['id'] == 2)['id'], end='')",
        "matches = (row['id'] for row in rows if 'id' in row)\nprint(next(matches), end='')",
        "print((next(matches), next(matches, None)), end='')",
    ]);
    assert_eq!(replies[0], json!({"printed":"2","result":{"Ok":""}}));
    assert_eq!(replies[1], json!({"printed":"1","result":{"Ok":""}}));
    assert_eq!(
        replies[2],
        json!({"printed":"(2, None)","result":{"Ok":""}})
    );
}

#[test]
fn shlex_preserves_shell_argument_boundaries() {
    let replies = run(&[
        r#"import shlex
args = ["echo", "it's here", "", "$(date)"]
print(shlex.split(shlex.join(args)) == args, end='')"#,
        "print(shlex.quote('a b; c'), end='')",
    ]);
    assert_eq!(replies[0], json!({"printed":"True","result":{"Ok":""}}));
    assert_eq!(replies[1], json!({"printed":"'a b; c'","result":{"Ok":""}}));
}

#[test]
fn persistent_vm_recovers_after_budget_and_os_denial() {
    let replies = run(&[
        "state = [41]\nprint('ready')\nprint(state[0])",
        "open('/etc/passwd').read()",
        "import subprocess\nsubprocess.run(['true'])",
        "import socket\nsocket.socket()",
        "import time\ntime.sleep(30)",
        "while True: pass",
        "print(state[0] + 1, end='')",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"ready\n41\n","result":{"Ok":""}})
    );
    for reply in &replies[1..6] {
        assert!(reply["result"]["Err"].is_string(), "{reply}");
    }
    assert_eq!(replies[6], json!({"printed":"42","result":{"Ok":""}}));
}

#[test]
fn view_returns_the_single_argument_and_print_returns_none() {
    let replies = run(&[r#"assert print('', end='') is None
item = ['value']
assert view(item, end='!') is item
assert view() is None
assert view('a', 'b', sep=':', end='?') is None
empty = []
assert view(empty, end='') is empty
view(42)"#]);
    assert_eq!(
        replies[0],
        json!({"printed":"['value']!\na:b?[]42\n","result":{"Ok":""}})
    );
}

#[test]
fn unprinted_final_expressions_are_evaluated_but_silent() {
    let replies = run(&[
        "state = [17]\nstate.pop()",
        "assert state == []\n'🌱' * 5000",
        "print('visible')\n'🌱' * 5000",
    ]);
    let silent = json!({"printed":"","result":{"Ok":""}});
    assert_eq!(replies[0], silent);
    assert_eq!(replies[1], silent);
    assert_eq!(
        replies[2],
        json!({"printed":"visible\n","result":{"Ok":""}})
    );
}

#[test]
fn print_limit_preserves_framing_and_recovery() {
    let replies = run(&[
        "print('x' * 20000)",
        "if :",
        "print('y' * 16383)",
        "assert _tau_last_print == 'x' * 20000 + '\\n'",
    ]);
    let printed = replies[0]["printed"].as_str().expect("visible");
    assert!(
        printed.starts_with("Print truncated (20001 bytes): complete output in _tau_last_print")
    );
    assert_eq!(printed.len(), 16384);
    assert_eq!(replies[0]["result"], json!({"Ok":""}));
    assert!(replies[1]["result"]["Err"].is_string());
    assert_eq!(
        replies[2],
        json!({"printed":format!("{}\n", "y".repeat(16383)),"result":{"Ok":""}})
    );
    assert_eq!(replies[3], json!({"printed":"","result":{"Ok":""}}));
}

#[test]
fn print_boundary_preserves_control_characters_and_utf8() {
    let replies = run(&[
        "print('\\x00\\t\\n' * 2048, end='')\nprint('🌱' * 2560, end='')",
        "print('\\x00\\t\\n' * 2048, end='')\nprint('🌱' * 2560 + '!', end='')",
        "assert _tau_last_print == '\\x00\\t\\n' * 2048 + '🌱' * 2560 + '!'",
    ]);
    let exact = "\0\t\n".repeat(2048) + &"🌱".repeat(2560);
    assert_eq!(replies[0], json!({"printed":exact,"result":{"Ok":""}}));
    let printed = replies[1]["printed"].as_str().expect("visible");
    assert!(
        printed.starts_with("Print truncated (16385 bytes): complete output in _tau_last_print")
    );
    let (_, visible) = printed.split_once('\n').expect("notice line");
    let prefix = visible.strip_suffix('\n').expect("visible terminator");
    assert!(exact.starts_with(prefix));
    assert!((16381..=16384).contains(&printed.len()));
    assert_eq!(replies[1]["result"], json!({"Ok":""}));
    assert_eq!(replies[2], json!({"printed":"","result":{"Ok":""}}));
}

#[test]
fn joint_overflow_prioritizes_exception_over_print_visible() {
    let replies = run(&[
        "print('before error' * 1000)\nraise ValueError('🌱' * 4050)",
        "print(_tau_last_print == 'before error' * 1000 + '\\n', end='')",
    ]);
    let printed = replies[0]["printed"].as_str().expect("visible");
    let outcome = replies[0]["result"]["Err"].as_str().expect("exception");
    assert!(printed.contains("complete output in _tau_last_print"));
    assert!(outcome.contains("ValueError: 🌱"));
    assert!(outcome.ends_with("\n[exec outcome truncated]"));
    assert!((16381..=16384).contains(&(printed.len() + outcome.len())));
    assert_eq!(replies[1], json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn low_memory_skips_print_recovery_without_replacing_the_previous_output() {
    let replies = run(&[
        "print('old' * 6000)",
        "a = 'z' * 31800000",
        "for i in range(1024): print('a' * 1024, end='')",
        "print((len(a), len(_tau_last_print), _tau_last_print[:3]), end='')",
        "a = None\nprint(_tau_last_print == 'old' * 6000 + '\\n', end='')",
    ]);
    assert_eq!(replies[2]["result"], json!({"Ok":""}));
    assert!(
        replies[2]["printed"]
            .as_str()
            .expect("visible")
            .starts_with("Print truncated (1048576 bytes): not saved; low VM memory")
    );
    assert_eq!(
        replies[3],
        json!({"printed":"(31800000, 18001, 'old')","result":{"Ok":""}})
    );
    assert_eq!(replies[4], json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn print_overflow_keeps_a_contiguous_prefix_even_on_exception() {
    let replies = run(&[
        "print('old' * 6000)",
        "import sys\nfor i in range(1024): print('a' * 1023, end='')\nprint('b' * 1023, end='', file=sys.stderr)\nprint('🌱', end='!')\nraise ValueError('after print')",
        "print(_tau_last_print == 'a' * (1024 * 1023) + 'b' * 1023, end='')",
    ]);
    let visible = replies[1]["printed"].as_str().expect("visible");
    assert!(visible.starts_with(
        "Print truncated (1048580 bytes): first 1048575 bytes only in _tau_last_print"
    ));
    assert!(
        replies[1]["result"]["Err"]
            .as_str()
            .expect("exception")
            .contains("after print")
    );
    assert_eq!(replies[2], json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn result_attributes_survive_reawait_without_repeating_the_call() {
    let mut worker = Session::start();
    worker.send("pending = tools.echo()\nprint((await pending)[0].value, end='')");
    call(&mut worker, "echo", 1);
    resolve(
        &mut worker,
        &[1],
        &[],
        1,
        false,
        json!({"result":[{"value":42, "get":"data"}]}),
    );
    assert_eq!(worker.recv(), json!({"printed":"42","result":{"Ok":""}}));
    worker.send(
        r#"import json
row = (await pending)[0]
assert row.get('get') == 'data'
assert row.value == row['value']
assert not hasattr(json.loads(json.dumps(row)), 'value')
print(row.value, end='')"#,
    );
    assert_eq!(worker.recv(), json!({"printed":"42","result":{"Ok":""}}));
}

#[test]
fn gather_expands_shell_generator_before_waiting_for_results() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
results = await asyncio.gather(*(exec_command(cmd=cmd) for cmd in ["echo a", "echo b"]))
print([r.stdout for r in results], end='')"#,
    );
    for (cmd, handle) in [("echo a", 1), ("echo b", 2)] {
        worker.exchange(
            json!({"op":"async_call","namespace":"functions","name":"exec_command","arguments":{"cmd":cmd}}),
            json!({"ok":handle}),
        );
    }
    resolve(
        &mut worker,
        &[1, 2],
        &[],
        2,
        false,
        json!({"result":{"stdout":"b"}}),
    );
    resolve(
        &mut worker,
        &[1],
        &[],
        1,
        false,
        json!({"result":{"stdout":"a"}}),
    );
    assert_eq!(
        worker.recv(),
        json!({"printed":"['a', 'b']","result":{"Ok":""}})
    );
}

#[test]
fn eager_calls_and_gather_keep_mixed_outcomes_in_input_order() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
successful = tools.echo(value=7)
failed = tools.echo(value=8)
cancelled = tools.echo(value=9)
outcomes = await asyncio.gather(failed, successful, cancelled)
# Resolve the host type for the first time inside the generator.
assert not all(not isinstance(r, ToolError) for r in outcomes)
failure, success, cancellation = outcomes
assert success.error == 'ordinary data'
assert not hasattr(failure.details, 'exit_code')
print((isinstance(outcomes, list), isinstance(failure, ToolError), failure.message,
 failure.details, failure.cancelled, success, isinstance(success, ToolError),
 isinstance(cancellation, ToolError), cancellation.cancelled, cancellation.details,
 failure is not cancellation), end='')"#,
    );
    for (value, handle) in [(7, 11), (8, 12), (9, 13)] {
        worker.exchange(
            json!({"op":"async_call","namespace":"functions","name":"echo","arguments":{"value":value}}),
            json!({"ok":handle}),
        );
    }
    resolve(
        &mut worker,
        &[11, 12, 13],
        &[],
        12,
        false,
        json!({"error":"denied","details":{"exit_code":7}}),
    );
    resolve(
        &mut worker,
        &[11, 13],
        &[],
        11,
        false,
        json!({"result":{"error":"ordinary data"}}),
    );
    resolve(
        &mut worker,
        &[13],
        &[],
        13,
        false,
        json!({"cancelled":true}),
    );
    assert_eq!(
        worker.recv(),
        json!({"printed":"(True, True, 'denied', {'exit_code': 7}, False, {'error': 'ordinary data'}, False, True, True, None, True)","result":{"Ok":""}})
    );
    worker.send("print(isinstance(failure, ToolError), end='')");
    assert_eq!(worker.recv(), json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn scalar_and_gather_accept_large_sibling_replies() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
a,b,c,d=[tools.echo() for i in range(4)]
scalar = await a
single = await asyncio.gather(b)
group = await asyncio.gather(c,d)
print((scalar, single, len(group[0]), group[0][0], len(group[1]), group[1][0]), end='')"#,
    );
    for id in 1..=4 {
        call(&mut worker, "echo", id);
    }
    resolve(&mut worker, &[1], &[], 1, false, json!({"result":null}));
    resolve(&mut worker, &[2], &[], 2, false, json!({"result":5}));
    resolve(
        &mut worker,
        &[3, 4],
        &[],
        4,
        false,
        json!({"result":"b".repeat(110000)}),
    );
    resolve(
        &mut worker,
        &[3],
        &[],
        3,
        false,
        json!({"result":"a".repeat(110000)}),
    );
    assert_eq!(
        worker.recv(),
        json!({"printed":"(None, [5], 110000, 'a', 110000, 'b')","result":{"Ok":""}})
    );
}

#[test]
fn gather_memory_error_is_catchable_and_preserves_the_vm() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
keep = 42
items = [tools.echo() for i in range(32)]
try:
    answer = await asyncio.gather(*items)
except MemoryError:
    print('memory limit')
print(keep)"#,
    );
    for id in 1..=32 {
        call(&mut worker, "echo", id);
    }
    // Each valid frame fits, but the dense arrays expand in the VM.
    let dense = json!({"ok":{"result":vec![0; 50_000]}});
    for id in 1..=32 {
        let frame = worker.recv();
        if frame.get("host").is_none() {
            assert_eq!(
                frame,
                json!({"printed":"memory limit\n42\n","result":{"Ok":""}})
            );
            assert!(id > 2);
            worker.send("print(keep + 1, end='')");
            assert_eq!(worker.recv(), json!({"printed":"43","result":{"Ok":""}}));
            return;
        }
        assert_eq!(frame["host"]["terminals"][0], id);
        worker.reply(&json!({"ok":[id,false]}));
        worker.reply(&dense);
    }
    panic!("expected MemoryError");
}

#[test]
fn imported_callable_and_awaited_values_survive_feeds() {
    let mut worker = Session::start();
    worker.send("tool = import_tool('example', 'echo')");
    worker.exchange(
        json!({"op":"import","namespace":"example","name":"echo"}),
        json!({"ok":null}),
    );
    assert_eq!(worker.recv(), json!({"printed":"","result":{"Ok":""}}));

    worker.send(
        "handle = tool(message={'items':['hi', True, None], 'amount':1.25})\n\
         event = await handle\n\
         print((event == {'text':'hello','items':[True, None]}, await handle is event), end='')",
    );
    let handle = u64::MAX;
    worker.exchange(
        json!({"op":"async_call","namespace":"example","name":"echo","arguments":{
            "message":{"items":["hi",true,null],"amount":1.25}
        }}),
        json!({"ok":handle}),
    );
    resolve(
        &mut worker,
        &[handle],
        &[],
        handle,
        false,
        json!({"result":{"text":"hello","items":[true,null]}}),
    );
    assert_eq!(
        worker.recv(),
        json!({"printed":"(True, True)","result":{"Ok":""}})
    );
}

#[test]
fn tools_dispatch_directly_and_bind_callable_aliases_without_invoking_them() {
    let mut worker = Session::start();
    worker.send("print(tools.workdir().handle, end='')");
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"workdir","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv(), json!({"printed":"1","result":{"Ok":""}}));

    worker.send("workdir = tools.workdir");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"workdir"}),
        json!({"ok":true}),
    );
    assert_eq!(worker.recv(), json!({"printed":"","result":{"Ok":""}}));

    worker.send("print(await workdir(path='/tmp'), end='')");
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"workdir","arguments":{"path":"/tmp"}}),
        json!({"ok":2}),
    );
    resolve(&mut worker, &[2], &[], 2, false, json!({"result":"/tmp"}));
    assert_eq!(worker.recv(), json!({"printed":"/tmp","result":{"Ok":""}}));
    // The binding does not cache authorization across feeds.
    worker.send("workdir()");
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"workdir","arguments":{}}),
        json!({"error":"tool not enabled for this snippet"}),
    );
    assert!(
        worker.recv()["result"]["Err"]
            .as_str()
            .is_some_and(|error| error.contains("tool not enabled for this snippet"))
    );
}

#[test]
fn bare_file_tools_bind_and_start_independent_calls_before_waiting() {
    let mut worker = Session::start();
    worker.send(
        r#"reader = read
first = reader(path='a.txt')
second = edit(path='b.txt')
assert [first.handle, second.handle] == [5, 6]
assert [await second, await first] == ['edited b.txt', 'contents of a.txt']
def read(path):
    return path.upper()
print(read(path='local'), end='')
"#,
    );
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"read"}),
        json!({"ok":true}),
    );
    for (name, path, handle) in [("read", "a.txt", 5), ("edit", "b.txt", 6)] {
        worker.exchange(
            json!({"op":"async_call","namespace":"functions","name":name,"arguments":{"path":path}}),
            json!({"ok":handle}),
        );
    }
    for (handle, result) in [(6, "edited b.txt"), (5, "contents of a.txt")] {
        resolve(
            &mut worker,
            &[handle],
            &[],
            handle,
            false,
            json!({"result":result}),
        );
    }
    assert_eq!(worker.recv(), json!({"printed":"LOCAL","result":{"Ok":""}}));

    worker.send("workdir()");
    assert!(
        worker.recv()["result"]["Err"]
            .as_str()
            .is_some_and(|error| error.contains("NameError"))
    );
}

#[test]
fn interrupt_resumes_python_and_host_wait_does_not_use_compute_budget() {
    let mut worker = Session::start();
    worker.send(
        r#"print('before')
try:
    await next_update(1)
except KeyboardInterrupt:
    print('caught')
finally:
    cleaned = True
    print('finally')
assert cleaned"#,
    );
    assert_eq!(
        worker.recv(),
        json!({"host":{"op":"resolve","terminals":[],"updates":[1]}})
    );
    // Longer than both Monty's execution limit and the outer watchdog.
    thread::sleep(Duration::from_millis(3200));
    worker.reply(&json!({"interrupt":true}));
    assert_eq!(
        worker.recv(),
        json!({"printed":"before\ncaught\nfinally\n","result":{"Ok":""}})
    );
    worker.send("print(cleaned, end='')");
    assert_eq!(worker.recv(), json!({"printed":"True","result":{"Ok":""}}));
}

#[test]
fn local_rejections_never_reach_host_and_print_budget_survives_resume() {
    let mut worker = Session::start();
    worker.send("tool = import_tool('example','echo')");
    worker.exchange(
        json!({"op":"import","namespace":"example","name":"echo"}),
        json!({"ok":true}),
    );
    worker.recv();
    for source in [
        "tool(1)",
        "tools()",
        "tools.__call__()",
        "alias = tools._echo",
        "tools.echo(1)",
        "tools.echo(payload=b'bytes')",
        "type(tools).echo()",
        "tool(payload={1: 'not a string key'})",
        "tool(payload=float('nan'))",
        "tool(payload=(1, 2))",
        "tool(payload=b'bytes')",
        "tool(payload='x' * 204800)",
        "x = []\nx.append(x)\ntool(payload=x)",
        "next_update(True)",
        "next_update(0)",
        "wait()",
        "wait(1, True)",
        "wait([1, 0])",
        "unknown_tool()",
        "open('/etc/passwd')",
    ] {
        worker.send(source);
        let frame = worker.recv();
        assert!(frame["result"]["Err"].is_string(), "{source}: {frame}");
    }
    worker.send("print(import_tool('functions', '__call__')().handle, end='')");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"__call__"}),
        json!({"ok":true}),
    );
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"__call__","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv(), json!({"printed":"1","result":{"Ok":""}}));

    worker.send("print('x' * 10000)\npending_calls()\nprint('y' * 10000)");
    worker.exchange(json!({"op":"pending_calls"}), json!({"ok":[]}));
    let frame = worker.recv();
    assert_eq!(frame["result"], json!({"Ok":""}));
    assert_eq!(frame["printed"].as_str().expect("printed").len(), 16384);
    worker.send("print(_tau_last_print == 'x' * 10000 + '\\n' + 'y' * 10000 + '\\n', end='')");
    assert_eq!(worker.recv(), json!({"printed":"True","result":{"Ok":""}}));

    worker.send("tool()");
    worker.exchange(
        json!({"op":"async_call","namespace":"example","name":"echo","arguments":{}}),
        json!({"error":"admission denied"}),
    );
    let frame = worker.recv();
    assert!(
        frame["result"]["Err"]
            .as_str()
            .expect("error")
            .contains("admission denied")
    );
    worker.send("print(7, end='')");
    assert_eq!(worker.recv(), json!({"printed":"7","result":{"Ok":""}}));
}

#[test]
fn repeated_resumes_share_one_feed_compute_budget() {
    let mut worker = Session::start();
    worker.send(
        r#"pending_calls()
for step in range(100):
    total = 0
    for n in range(50000):
        total += n
    pending_calls()
"#,
    );
    worker.exchange(json!({"op":"pending_calls"}), json!({"ok":[]}));
    loop {
        let frame = worker.recv();
        if frame["host"].is_null() {
            assert!(
                frame["result"]["Err"]
                    .as_str()
                    .is_some_and(|error| error.contains("feed time limit exceeded")),
                "{frame}"
            );
            break;
        }
        assert_eq!(frame, json!({"host":{"op":"pending_calls"}}));
        worker.reply(&json!({"ok":[]}));
    }
    worker.send("print(17, end='')");
    assert_eq!(worker.recv(), json!({"printed":"17","result":{"Ok":""}}));
}

#[test]
fn event_fits_at_reply_limit() {
    let mut worker = Session::start();
    let event = |size| common::encode(&json!({"ok":{"result":"a".repeat(size)}}));
    let size = 6656 * 1024 - (event(65536).len() - 65536);
    let reply = event(size);
    assert_eq!(reply.len(), 6656 * 1024);
    worker.send("print(len(await tools.echo()), end='')");
    call(&mut worker, "echo", 1);
    worker.exchange(
        json!({"op":"resolve","terminals":[1],"updates":[]}),
        json!({"ok":[1,false]}),
    );
    worker.frame(&reply);
    assert_eq!(
        worker.recv(),
        json!({"printed":size.to_string(),"result":{"Ok":""}})
    );
}

#[test]
fn progress_charges_dense_values_and_drains_large_frames_under_pressure() {
    let mut worker = Session::start();
    let recover = "try:\n    await next_update(1)\nexcept MemoryError:\n    print('caught')";
    worker.send(recover);
    resolve(
        &mut worker,
        &[],
        &[1],
        1,
        true,
        json!({"update":vec![0;80_000]}),
    );
    assert_eq!(worker.recv()["printed"], "caught\n");
    worker.send("a = 'z' * 31800000");
    assert_eq!(worker.recv(), json!({"printed":"","result":{"Ok":""}}));
    worker.send(recover);
    let large = json!({"update":"\u{1}".repeat(1024*1024)});
    resolve(&mut worker, &[], &[1], 1, true, large.clone());
    assert_eq!(worker.recv()["printed"], "caught\n");
    worker
        .send("try:\n    await next_update(1)\nexcept KeyboardInterrupt:\n    print('interrupt')");
    worker.exchange(
        json!({"op":"resolve","terminals":[],"updates":[1]}),
        json!({"interrupt":true}),
    );
    assert_eq!(worker.recv()["printed"], "interrupt\n");
    worker.send("a = None\nprint(len((await next_update(1))['update']), end='')");
    resolve(&mut worker, &[], &[1], 1, true, large);
    assert_eq!(
        worker.recv(),
        json!({"printed":"1048576","result":{"Ok":""}})
    );
}

#[test]
fn event_preserves_integer_bounds_and_unicode() {
    let mut worker = Session::start();
    worker.send("a, b, text = await tools.echo()\nprint((a, b, len(text)), end='')");
    call(&mut worker, "echo", 1);
    resolve(
        &mut worker,
        &[1],
        &[],
        1,
        false,
        json!({"result":[i64::MIN, u64::MAX, "🌱\n\u{0}"]}),
    );
    assert_eq!(
        worker.recv(),
        json!({"printed":"(-9223372036854775808, 18446744073709551615, 3)","result":{"Ok":""}})
    );
}

#[test]
fn malformed_event_retires_worker() {
    let event = common::encode(&json!({"ok":{"update":42}}));
    let deep = (0..130).fold(json!(null), |inner, _| json!([inner]));
    for invalid in [
        [&event[..], &[0xf6]].concat(),
        event[..event.len() - 1].to_vec(),
        common::encode(&json!({"ok":deep})),
        br#"{"ok":null}"#.to_vec(),
    ] {
        let mut worker = Session::start();
        worker.send("await next_update(1)");
        worker.exchange(
            json!({"op":"resolve","terminals":[],"updates":[1]}),
            json!({"ok":[1,true]}),
        );
        worker.frame(&invalid);
        assert!(!worker.child.wait().expect("worker exited").success());
    }
}

#[test]
fn oversize_host_reply_retires_worker_without_waiting_for_body() {
    let mut worker = Session::start();
    worker.send("await next_update(1)");
    worker.exchange(
        json!({"op":"resolve","terminals":[],"updates":[1]}),
        json!({"ok":[1,true]}),
    );
    worker
        .input
        .write_all(&(6656 * 1024 + 1_u32).to_be_bytes())
        .expect("reply header");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = worker.child.try_wait().expect("wait for worker") {
            assert!(!status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker waited for the oversize body"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let mut leftover = Vec::new();
    worker
        .output
        .read_to_end(&mut leftover)
        .expect("read stdout");
    assert!(leftover.is_empty());
}

#[test]
fn finish_is_literal_and_isolated_to_one_successful_feed() {
    let replies = run(&[
        "send = finish\nprint('debug')\nassert send(text='  🌱\\n') is None",
        "print('finish: not a request')",
        "send('discard')\nraise ValueError('later')",
        "42",
        "send('next')\n'🌱' * 5000",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"debug\n","result":{"Ok":""},"finish":"  🌱\n"})
    );
    for reply in &replies[1..4] {
        assert!(reply.get("finish").is_none(), "{reply}");
    }
    assert!(replies[2]["result"]["Err"].is_string(), "{}", replies[2]);
    assert_eq!(
        replies[4],
        json!({"printed":"","result":{"Ok":""},"finish":"next"})
    );
}

#[test]
fn invalid_or_duplicate_finish_disarms_even_when_caught() {
    for invalid in [
        "finish()",
        "finish('a', 'b')",
        "finish(42)",
        "finish(' \\t\\n')",
        "finish('🌱' * 4096 + 'a')",
        "finish('a'); finish('b')",
        "finish('a'); print_image('key')",
    ] {
        let source = format!(
            "caught = 0\ntry:\n    {invalid}\nexcept Exception:\n    caught += 1\ntry:\n    finish('retry')\nexcept Exception:\n    caught += 1\nassert caught == 2"
        );
        let replies = run(&[&source]);
        assert_eq!(
            replies[0],
            json!({"printed":"","result":{"Ok":""}}),
            "{invalid}"
        );
    }
    let mut worker = Session::start();
    worker.send("print_image('key')\nfinish('not delivered')");
    worker.exchange(
        json!({"op":"print_image","arguments":{"key":"key"}}),
        json!({"ok":"label"}),
    );
    let reply = worker.recv();
    assert!(reply["result"]["Err"].is_string(), "{reply}");
    assert!(reply.get("finish").is_none(), "{reply}");
}

#[test]
fn finish_and_print_fit_host_frame_with_control_characters() {
    let mut worker = Session::start();
    worker.send("finish('\\x00' * 16384)\nprint('\\x00' * 16384, end='')");
    let reply = worker.recv();
    assert_eq!(reply["finish"], "\0".repeat(16384));
    assert_eq!(reply["printed"], "\0".repeat(16384));
    assert_eq!(reply["result"], json!({"Ok":""}));
    assert!(common::encode(&reply).len() <= 200 * 1024);
}

#[test]
fn print_user_stages_only_successful_independent_output() {
    let replies = run(&[
        "show = print_user\nshow(text='  🌱\\n')",
        "show('hidden'); 1/0",
        "show('visible'); print('k')",
        "show('x'); finish('y')",
        "finish('x'); show('y')",
        "show('x'); print_image('key')",
        "try:\n    show('one'); show('two')\nexcept ValueError:\n    pass",
        "show('🌱' * 4097)",
        "42",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"","result":{"Ok":""},"print_user":"  🌱\n"})
    );
    assert_eq!(
        replies[2],
        json!({"printed":"k\n","result":{"Ok":""},"print_user":"visible"})
    );
    for i in [1, 3, 4, 5, 6, 7, 8] {
        let reply = &replies[i];
        assert!(
            reply.get("print_user").is_none() && reply.get("finish").is_none(),
            "{reply}"
        );
    }
}

#[path = "session/futures.rs"]
mod futures;
use futures::{call, resolve};

#[path = "session/updates.rs"]
mod updates;

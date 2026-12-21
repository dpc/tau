use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::Session;
const WORKER: &str = env!("CARGO_BIN_EXE_tau-codemode-worker");

/// Run frames through the production child, including its allocator and limits.
fn run(snippets: &[&str]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tau-codemode-worker"))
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
fn next_stops_at_the_first_matching_row() {
    let replies = run(&[
        "rows = [{'id': 1}, {'id': 2}, {}]\nnext(row for row in rows if row['id'] == 2)['id']",
        "matches = (row['id'] for row in rows if 'id' in row)\nnext(matches)",
        "next(matches), next(matches, None)",
    ]);
    assert_eq!(replies[0]["result"], json!({"Ok":"2"}));
    assert_eq!(replies[1]["result"], json!({"Ok":"1"}));
    assert_eq!(replies[2]["result"], json!({"Ok":"(2, None)"}));
}

#[test]
fn shlex_preserves_shell_argument_boundaries() {
    let replies = run(&[
        r#"import shlex
args = ["echo", "it's here", "", "$(date)"]
shlex.split(shlex.join(args)) == args"#,
        "shlex.quote('a b; c')",
    ]);
    assert_eq!(replies[0]["result"], json!({"Ok":"True"}));
    assert_eq!(replies[1]["result"], json!({"Ok":"'a b; c'"}));
}

#[test]
fn persistent_vm_recovers_after_budget_and_os_denial() {
    let replies = run(&[
        "state = [41]\nprint('ready')\nstate[0]",
        "open('/etc/passwd').read()",
        "import subprocess\nsubprocess.run(['true'])",
        "import socket\nsocket.socket()",
        "import time\ntime.sleep(30)",
        "while True: pass",
        "state[0] + 1",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"ready\n","result":{"Ok":"41"}})
    );
    for reply in &replies[1..6] {
        assert!(reply["result"]["Err"].is_string(), "{reply}");
    }
    assert_eq!(replies[6]["result"], json!({"Ok":"42"}));
}

#[test]
fn print_and_result_limits_preserve_framing() {
    let replies = run(&[
        "print('x' * 20000)\nstate = 17\nstate",
        "if :",
        "print('y' * 16383)\n''",
        "_tau_last_print == 'x' * 20000 + '\\n'",
        "'y' * 20000",
        "state",
    ]);
    let printed = replies[0]["printed"].as_str().expect("preview");
    assert!(
        printed.starts_with("Print truncated (20001 bytes): complete output in _tau_last_print")
    );
    assert_eq!(printed.len() + 2, 16384);
    assert_eq!(replies[0]["result"], json!({"Ok":"17"}));
    assert!(replies[1]["result"]["Err"].is_string());
    assert_eq!(replies[2]["printed"], format!("{}\n", "y".repeat(16383)));
    assert_eq!(replies[3]["result"], json!({"Ok":"True"}));
    assert_eq!(
        replies[4]["result"],
        json!({"Err":"exec outcome exceeds 16 KiB"})
    );
    assert_eq!(replies[5]["result"], json!({"Ok":"17"}));
}

#[test]
fn pages_a_recalled_string_across_snippets() {
    let mut worker = Session::start();
    worker.send(r#"page(recall(42)["stdout"])"#);
    let first = "a".repeat(4095);
    let second = "🌱".repeat(1024);
    worker.exchange(
        json!({"op":"recall","handle":42}),
        json!({"ok":{"result":{"stdout":format!("{first}{second}\nlast")}}}),
    );
    let reply = worker.recv();
    assert_eq!(
        reply["printed"],
        format!("{first}\n[more text; call page()]\n")
    );
    worker.send("page()");
    assert_eq!(
        worker.recv()["printed"],
        format!("{second}\n[more text; call page()]\n")
    );
    worker.send("page()");
    assert_eq!(worker.recv()["printed"], "\nlast\n");
    worker.send("page()");
    assert_eq!(worker.recv()["printed"], "[no more pages]\n");
}

#[test]
fn pages_saved_print_output_without_replacing_it() {
    let replies = run(&[
        "print('x' * 3000 + '\\n' + 'y' * 15000)",
        "page(_tau_last_print)",
        "page(42)",
        "page()",
        "page('replacement')",
        "page()",
        "_tau_last_print == 'x' * 3000 + '\\n' + 'y' * 15000 + '\\n'",
    ]);
    assert!(
        replies[0]["printed"]
            .as_str()
            .expect("overflow notice")
            .contains("Print truncated")
    );
    assert_eq!(
        replies[1]["printed"],
        format!("{}\n[more text; call page()]\n", "x".repeat(3000))
    );
    assert!(
        replies[2]["result"]["Err"]
            .as_str()
            .expect("type error")
            .contains("page expects a text string")
    );
    assert_eq!(
        replies[3]["printed"],
        format!("{}\n[more text; call page()]\n", "y".repeat(4096))
    );
    assert_eq!(replies[4]["printed"], "replacement\n");
    assert_eq!(replies[5]["printed"], "[no more pages]\n");
    assert_eq!(replies[6]["result"], json!({"Ok":"True"}));
}

#[test]
fn paging_large_resident_text_keeps_the_vm_alive() {
    let replies = run(&[
        "text = 'z' * (20 * 1024 * 1024)\nmarker = 17",
        "page(text)",
        "page()",
        "(len(text), marker)",
    ]);
    let page = format!("{}\n[more text; call page()]\n", "z".repeat(4096));
    for reply in &replies[1..=2] {
        assert_eq!(reply["printed"], page);
    }
    assert_eq!(replies[3]["result"], json!({"Ok":"(20971520, 17)"}));
}

#[test]
fn joint_overflow_saves_prints_that_fit_on_their_own() {
    let replies = run(&[
        "'x' * 16384",
        "print('\\x00\\t\\n' * 2048, end='')\n'🌱' * 2559 + 'abc'",
        "print('\\x00\\t\\n' * 2048, end='')\n'🌱' * 2560",
        "print('\\x00\\t\\n' * 2048, end='')\n'🌱' * 2560 + '!'",
        "_tau_last_print == '\\x00\\t\\n' * 2048",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"", "result":{"Ok":"x".repeat(16384)}})
    );
    for (reply, tail) in [(&replies[1], "abc"), (&replies[2], "")] {
        assert_eq!(reply["printed"], "\0\t\n".repeat(2048));
        assert_eq!(
            reply["result"]["Ok"],
            "🌱".repeat(if tail.is_empty() { 2560 } else { 2559 }) + tail
        );
    }
    let printed = replies[3]["printed"].as_str().expect("preview");
    assert!(
        printed.starts_with("Print truncated (6144 bytes): complete output in _tau_last_print")
    );
    let (notice, preview) = printed.split_once('\n').expect("notice line");
    let prefix = preview.strip_suffix('\n').expect("preview terminator");
    assert!("\0\t\n".repeat(2048).starts_with(prefix));
    let outcome = replies[3]["result"]["Ok"].as_str().expect("success");
    assert_eq!(outcome, "🌱".repeat(2560) + "!");
    assert_eq!(notice.len() + 1 + preview.len() + outcome.len(), 16384);
    assert_eq!(replies[4]["result"], json!({"Ok":"True"}));
}

#[test]
fn joint_overflow_prioritizes_exception_over_print_preview() {
    let replies = run(&[
        "print('before error' * 1000)\nraise ValueError('🌱' * 4050)",
        "_tau_last_print == 'before error' * 1000 + '\\n'",
    ]);
    let printed = replies[0]["printed"].as_str().expect("preview");
    let outcome = replies[0]["result"]["Err"].as_str().expect("exception");
    assert!(printed.contains("complete output in _tau_last_print"));
    assert!(outcome.contains("ValueError: 🌱"));
    assert!(outcome.ends_with("\n[exec outcome truncated]"));
    assert!((16381..=16384).contains(&(printed.len() + outcome.len())));
    assert_eq!(replies[1]["result"], json!({"Ok":"True"}));
}

#[test]
fn outcome_boundary_slack_does_not_make_print_notice_false() {
    let replies = run(&["print('a', end='')\n'🌱' * 4096", "_tau_last_print == 'a'"]);
    let printed = replies[0]["printed"].as_str().expect("notice");
    assert!(printed.starts_with("Print truncated (1 bytes): complete output in _tau_last_print"));
    assert_eq!(printed.lines().count(), 1, "notice without print preview");
    let outcome = replies[0]["result"]["Ok"].as_str().expect("success");
    let prefix = outcome
        .strip_suffix("\n[exec outcome truncated]")
        .expect("outcome omission");
    assert!("🌱".repeat(4096).starts_with(prefix));
    assert!((16381..=16384).contains(&(printed.len() + outcome.len())));
    assert_eq!(replies[1]["result"], json!({"Ok":"True"}));
}

#[test]
fn low_memory_skips_print_recovery_without_replacing_the_previous_output() {
    let replies = run(&[
        "print('old' * 6000)",
        "a = 'z' * 31800000",
        "for i in range(1024): print('a' * 1024, end='')\n42",
        "(len(a), len(_tau_last_print), _tau_last_print[:3])",
        "a = None\n_tau_last_print == 'old' * 6000 + '\\n'",
    ]);
    assert_eq!(replies[2]["result"], json!({"Ok":"42"}));
    assert!(
        replies[2]["printed"]
            .as_str()
            .expect("preview")
            .starts_with("Print truncated (1048576 bytes): not saved; low VM memory")
    );
    assert_eq!(
        replies[3]["result"],
        json!({"Ok":"(31800000, 18001, 'old')"})
    );
    assert_eq!(replies[4]["result"], json!({"Ok":"True"}));
}

#[test]
fn print_overflow_keeps_a_contiguous_prefix_even_on_exception() {
    let replies = run(&[
        "print('old' * 6000)",
        "import sys\nfor i in range(1024): print('a' * 1023, end='')\nprint('b' * 1023, end='', file=sys.stderr)\nprint('🌱', end='!')\nraise ValueError('after print')",
        "_tau_last_print == 'a' * (1024 * 1023) + 'b' * 1023",
    ]);
    let preview = replies[1]["printed"].as_str().expect("preview");
    assert!(preview.starts_with(
        "Print truncated (1048580 bytes): first 1048575 bytes only in _tau_last_print"
    ));
    assert!(
        replies[1]["result"]["Err"]
            .as_str()
            .expect("exception")
            .contains("after print")
    );
    assert_eq!(replies[2]["result"], json!({"Ok":"True"}));
}

#[test]
fn result_attributes_survive_reawait_without_repeating_the_call() {
    let mut worker = Session::start();
    worker.send("pending = tools.echo()\n(await pending)[0].value");
    call(&mut worker, "echo", 1);
    resolve(
        &mut worker,
        &[1],
        &[],
        1,
        false,
        json!({"result":[{"value":42, "get":"data"}]}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"42"}));
    worker.send(
        r#"import json
row = (await pending)[0]
assert row.get('get') == 'data'
assert row.value == row['value']
assert not hasattr(json.loads(json.dumps(row)), 'value')
row.value"#,
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"42"}));
}

#[test]
fn gather_expands_shell_generator_before_waiting_for_results() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
results = await asyncio.gather(*(exec_command(cmd=cmd) for cmd in ["echo a", "echo b"]))
[r.stdout for r in results]"#,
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
    assert_eq!(worker.recv()["result"], json!({"Ok":"['a', 'b']"}));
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
(isinstance(outcomes, list), isinstance(failure, ToolError), failure.message,
 failure.details, failure.cancelled, success, isinstance(success, ToolError),
 isinstance(cancellation, ToolError), cancellation.cancelled, cancellation.details,
 failure is not cancellation)"#,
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
        worker.recv()["result"],
        json!({"Ok":"(True, True, 'denied', {'exit_code': 7}, False, {'error': 'ordinary data'}, False, True, True, None, True)"})
    );
    worker.send("isinstance(failure, ToolError)");
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));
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
(scalar, single, len(group[0]), group[0][0], len(group[1]), group[1][0])"#,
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
        worker.recv()["result"],
        json!({"Ok":"(None, [5], 110000, 'a', 110000, 'b')"})
    );
}

#[test]
fn gather_memory_error_is_catchable_and_preserves_the_repl() {
    let mut worker = Session::start();
    worker.send(
        r#"import asyncio
keep = 42
items = [tools.echo() for i in range(32)]
try:
    answer = await asyncio.gather(*items)
except MemoryError:
    print('memory limit')
keep"#,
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
                json!({"printed":"memory limit\n","result":{"Ok":"42"}})
            );
            assert!(id > 2);
            worker.send("keep + 1");
            assert_eq!(worker.recv()["result"], json!({"Ok":"43"}));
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
    assert!(worker.recv()["result"]["Ok"].is_string());

    worker.send(
        "handle = tool(message={'items':['hi', True, None], 'amount':1.25})\n\
         event = await handle\n\
         (event == {'text':'hello','items':[True, None]}, await handle is event)",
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
    assert_eq!(worker.recv()["result"], json!({"Ok":"(True, True)"}));
}

#[test]
fn tools_dispatch_directly_and_bind_callable_aliases_without_invoking_them() {
    let mut worker = Session::start();
    worker.send("tools.workdir().handle");
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"workdir","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"1"}));

    worker.send("workdir = tools.workdir");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"workdir"}),
        json!({"ok":true}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"None"}));

    worker.send("await workdir(path='/tmp')");
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"workdir","arguments":{"path":"/tmp"}}),
        json!({"ok":2}),
    );
    resolve(&mut worker, &[2], &[], 2, false, json!({"result":"/tmp"}));
    assert_eq!(worker.recv()["result"], json!({"Ok":"/tmp"}));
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
assert signature(reader) == 'read(path: str) -> str'
first = reader(path='a.txt')
second = edit(path='b.txt')
assert [first.handle, second.handle] == [5, 6]
assert [await second, await first] == ['edited b.txt', 'contents of a.txt']
def read(path):
    return path.upper()
read(path='local')
"#,
    );
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"read"}),
        json!({"ok":true}),
    );
    worker.exchange(
        json!({"op":"signature","namespace":"functions","name":"read"}),
        json!({"ok":"read(path: str) -> str"}),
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
    assert_eq!(worker.recv()["result"], json!({"Ok":"LOCAL"}));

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
cleaned"#,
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
        json!({"printed":"before\ncaught\nfinally\n","result":{"Ok":"True"}})
    );
    worker.send("cleaned");
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));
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
    worker.send("import_tool('functions', '__call__')().handle");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"__call__"}),
        json!({"ok":true}),
    );
    worker.exchange(
        json!({"op":"async_call","namespace":"functions","name":"__call__","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"1"}));

    worker.send("print('x' * 10000)\npending_calls()\nprint('y' * 10000)");
    worker.exchange(json!({"op":"pending_calls"}), json!({"ok":[]}));
    let frame = worker.recv();
    assert_eq!(frame["result"], json!({"Ok":"None"}));
    assert_eq!(frame["printed"].as_str().expect("printed").len() + 4, 16384);
    worker.send("_tau_last_print == 'x' * 10000 + '\\n' + 'y' * 10000 + '\\n'");
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));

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
    worker.send("7");
    assert_eq!(worker.recv()["result"], json!({"Ok":"7"}));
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
    worker.send("17");
    assert_eq!(worker.recv()["result"], json!({"Ok":"17"}));
}

#[test]
fn event_fits_at_reply_limit() {
    let mut worker = Session::start();
    let event = |size| common::encode(&json!({"ok":{"result":"a".repeat(size)}}));
    let size = 6656 * 1024 - (event(65536).len() - 65536);
    let reply = event(size);
    assert_eq!(reply.len(), 6656 * 1024);
    worker.send("len(await tools.echo())");
    call(&mut worker, "echo", 1);
    worker.exchange(
        json!({"op":"resolve","terminals":[1],"updates":[]}),
        json!({"ok":[1,false]}),
    );
    worker.frame(&reply);
    assert_eq!(worker.recv()["result"], json!({"Ok":size.to_string()}));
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
    assert!(worker.recv()["result"]["Ok"].is_string());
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
    worker.send("a = None\nlen((await next_update(1))['update'])");
    resolve(&mut worker, &[], &[1], 1, true, large);
    assert_eq!(worker.recv()["result"], json!({"Ok":"1048576"}));
}

#[test]
fn event_preserves_integer_bounds_and_unicode() {
    let mut worker = Session::start();
    worker.send("a, b, text = await tools.echo()\n(a, b, len(text))");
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
        worker.recv()["result"],
        json!({"Ok":"(-9223372036854775808, 18446744073709551615, 3)"})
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
        "send = finish\nprint('debug')\nsend(text='  🌱\\n') is None",
        "print('finish: not a request')",
        "send('discard')\nraise ValueError('later')",
        "send('discard')\n'x' * 16385",
        "42",
        "send('next')\n17",
    ]);
    assert_eq!(
        replies[0],
        json!({"printed":"debug\n","result":{"Ok":"True"},"finish":"  🌱\n"})
    );
    for reply in &replies[1..5] {
        assert!(reply.get("finish").is_none(), "{reply}");
    }
    for reply in &replies[2..4] {
        assert!(reply["result"]["Err"].is_string(), "{reply}");
    }
    assert_eq!(
        replies[5],
        json!({"printed":"","result":{"Ok":"17"},"finish":"next"})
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
            "caught = 0\ntry:\n    {invalid}\nexcept Exception:\n    caught += 1\ntry:\n    finish('retry')\nexcept Exception:\n    caught += 1\ncaught"
        );
        let replies = run(&[&source]);
        assert_eq!(
            replies[0],
            json!({"printed":"","result":{"Ok":"2"}}),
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
fn finish_and_display_fit_host_frame_with_control_characters() {
    let mut worker = Session::start();
    worker.send("finish('\\x00' * 16384)\n'\\x00' * 16384");
    let reply = worker.recv();
    assert_eq!(reply["finish"], "\0".repeat(16384));
    assert_eq!(reply["result"]["Ok"], "\0".repeat(16384));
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

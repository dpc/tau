use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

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
        replies.push(serde_json::from_slice(&bytes[4..4 + size]).expect("framed outcome"));
        bytes = &bytes[4 + size..];
    }
    replies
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

/// Drives a production child one frame at a time.
struct Session {
    /// Worker to reap even if an assertion fails.
    child: Child,
    /// Parent-to-worker feed and callback reply frames.
    input: ChildStdin,
    /// Worker-to-parent callback and outcome frames.
    output: ChildStdout,
}

impl Session {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tau-codemode-worker"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start worker");
        let input = child.stdin.take().expect("input pipe");
        let output = child.stdout.take().expect("output pipe");
        Self {
            child,
            input,
            output,
        }
    }

    fn send(&mut self, frame: &str) {
        self.input
            .write_all(&(frame.len() as u32).to_be_bytes())
            .expect("frame header");
        self.input.write_all(frame.as_bytes()).expect("frame body");
    }

    fn recv(&mut self) -> Value {
        let mut header = [0; 4];
        self.output.read_exact(&mut header).expect("frame header");
        let mut body = vec![0; u32::from_be_bytes(header) as usize];
        self.output.read_exact(&mut body).expect("frame body");
        serde_json::from_slice(&body).expect("JSON frame")
    }

    fn exchange(&mut self, expected: Value, reply: Value) {
        assert_eq!(self.recv(), json!({"host": expected}));
        self.send(&reply.to_string());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn eager_calls_and_variadic_wait_keep_mixed_outcomes_in_input_order() {
    let mut worker = Session::start();
    worker.send(
        r#"successful = tools.echo(value=7)
failed = tools.echo(value=8)
cancelled = tools.echo(value=9)
outcomes = wait(failed, successful, cancelled)
failure, success, cancellation = outcomes
(isinstance(outcomes, list), isinstance(failure, ToolError), failure.message,
 failure.details, failure.cancelled, success, isinstance(success, ToolError),
 isinstance(cancellation, ToolError), cancellation.cancelled, cancellation.details,
 failure is not cancellation)"#,
    );
    for (value, handle) in [(7, 11), (8, 12), (9, 13)] {
        worker.exchange(
            json!({"op":"call","namespace":"functions","name":"echo","arguments":{"value":value}}),
            json!({"ok":handle}),
        );
    }
    worker.exchange(
        json!({"op":"wait","handle":12}),
        json!({"ok":{"error":"denied","details":{"exit_code":7}}}),
    );
    worker.exchange(
        json!({"op":"wait","handle":11}),
        json!({"ok":{"result":{"error":"ordinary data"}}}),
    );
    worker.exchange(
        json!({"op":"wait","handle":13}),
        json!({"ok":{"cancelled":true}}),
    );
    assert_eq!(
        worker.recv()["result"],
        json!({"Ok":"(True, True, 'denied', {'exit_code': 7}, False, {'error': 'ordinary data'}, False, True, True, None, True)"})
    );
    worker.send("isinstance(failure, ToolError)");
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));
}

#[test]
fn wait_distinguishes_scalar_and_sequence_and_accepts_large_sibling_replies() {
    let mut worker = Session::start();
    worker.send(
        "scalar = wait(1)\n\
         single = wait([2])\n\
         group = wait((3, 4))\n\
         (scalar, single, wait([]), len(group[0]), group[0][0], len(group[1]), group[1][0])",
    );
    worker.exchange(
        json!({"op":"wait","handle":1}),
        json!({"ok":{"result":null}}),
    );
    worker.exchange(json!({"op":"wait","handle":2}), json!({"ok":{"result":5}}));
    for (handle, ch) in [(3, "a"), (4, "b")] {
        worker.exchange(
            json!({"op":"wait","handle":handle}),
            json!({"ok":{"result":ch.repeat(110000)}}),
        );
    }
    assert_eq!(
        worker.recv()["result"],
        json!({"Ok":"(None, [5], [], 110000, 'a', 110000, 'b')"})
    );
}

#[test]
fn wait_rejects_an_oversized_handle_group_before_requesting_any_results() {
    let mut worker = Session::start();
    worker.send(
        r#"try:
    wait(list(range(1, 1026)))
except ValueError:
    rejected = True
rejected"#,
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));
}

#[test]
fn wait_memory_error_is_catchable_and_preserves_the_repl() {
    let mut worker = Session::start();
    worker.send(
        r#"keep = 42
try:
    answer = wait(list(range(1, 33)))
except MemoryError:
    print('wait memory limit')
keep"#,
    );
    // Each valid frame fits the wire bound; its dense array expands into
    // substantially more native storage while gathering results.
    let dense = json!({"ok":{"result":vec![0; 30_000]}}).to_string();
    let mut requests = 0;
    loop {
        let frame = worker.recv();
        if frame.get("host").is_none() {
            assert_eq!(
                frame,
                json!({"printed":"wait memory limit\n","result":{"Ok":"42"}})
            );
            assert!((2..32).contains(&requests), "{requests} requests");
            break;
        }
        requests += 1;
        assert_eq!(frame, json!({"host":{"op":"wait","handle":requests}}));
        worker.send(&dense);
    }
    worker.send("keep + 1");
    assert_eq!(worker.recv()["result"], json!({"Ok":"43"}));
}

#[test]
fn imported_callable_and_selected_values_survive_feeds() {
    let mut worker = Session::start();
    worker.send("tool = import_tool('example', 'echo')");
    worker.exchange(
        json!({"op":"import","namespace":"example","name":"echo"}),
        json!({"ok":null}),
    );
    assert!(worker.recv()["result"]["Ok"].is_string());

    worker.send(
        "handle = tool(message={'items':['hi', True, None], 'amount':1.25})\n\
         event = select([handle])\n\
         (event == (handle, {'text':'hello','items':[True, None]}), select([]) is None)",
    );
    let handle = u64::MAX;
    worker.exchange(
        json!({"op":"call","namespace":"example","name":"echo","arguments":{
            "message":{"items":["hi",true,null],"amount":1.25}
        }}),
        json!({"ok":handle}),
    );
    worker.exchange(
        json!({"op":"select","handles":[handle]}),
        json!({"ok":[handle,{"text":"hello","items":[true,null]}]}),
    );
    worker.exchange(json!({"op":"select","handles":[]}), json!({"ok":null}));
    assert_eq!(worker.recv()["result"], json!({"Ok":"(True, True)"}));
}

#[test]
fn tools_dispatch_directly_and_bind_callable_aliases_without_invoking_them() {
    let mut worker = Session::start();
    worker.send("tools.workdir()");
    worker.exchange(
        json!({"op":"call","namespace":"functions","name":"workdir","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"1"}));

    worker.send("workdir = tools.workdir");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"workdir"}),
        json!({"ok":true}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"None"}));

    worker.send("select([workdir(path='/tmp')])");
    worker.exchange(
        json!({"op":"call","namespace":"functions","name":"workdir","arguments":{"path":"/tmp"}}),
        json!({"ok":2}),
    );
    worker.exchange(
        json!({"op":"select","handles":[2]}),
        json!({"ok":[2,{"result":"/tmp"}]}),
    );
    assert_eq!(
        worker.recv()["result"],
        json!({"Ok":"(2, {'result': '/tmp'})"})
    );

    // The binding does not cache authorization across feeds.
    worker.send("workdir()");
    worker.exchange(
        json!({"op":"call","namespace":"functions","name":"workdir","arguments":{}}),
        json!({"error":"tool not enabled for this snippet"}),
    );
    assert!(
        worker.recv()["result"]["Err"]
            .as_str()
            .is_some_and(|error| error.contains("tool not enabled for this snippet"))
    );
}

#[test]
fn interrupt_resumes_python_and_host_wait_does_not_use_compute_budget() {
    let mut worker = Session::start();
    worker.send(
        r#"print('before')
try:
    select([1])
except KeyboardInterrupt:
    print('caught')
finally:
    cleaned = True
    print('finally')
cleaned"#,
    );
    assert_eq!(worker.recv(), json!({"host":{"op":"select","handles":[1]}}));
    // Longer than both Monty's execution limit and the outer watchdog.
    thread::sleep(Duration::from_millis(3200));
    worker.send(r#"{"interrupt":true}"#);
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
        "select([True])",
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
    worker.send("import_tool('functions', '__call__')()");
    worker.exchange(
        json!({"op":"import","namespace":"functions","name":"__call__"}),
        json!({"ok":true}),
    );
    worker.exchange(
        json!({"op":"call","namespace":"functions","name":"__call__","arguments":{}}),
        json!({"ok":1}),
    );
    assert_eq!(worker.recv()["result"], json!({"Ok":"1"}));

    worker.send("print('x' * 10000)\nselect([])\nprint('y' * 10000)");
    worker.exchange(json!({"op":"select","handles":[]}), json!({"ok":null}));
    let frame = worker.recv();
    assert_eq!(frame["result"], json!({"Ok":"None"}));
    assert_eq!(frame["printed"].as_str().expect("printed").len() + 4, 16384);
    worker.send("_tau_last_print == 'x' * 10000 + '\\n' + 'y' * 10000 + '\\n'");
    assert_eq!(worker.recv()["result"], json!({"Ok":"True"}));

    worker.send("tool()");
    worker.exchange(
        json!({"op":"call","namespace":"example","name":"echo","arguments":{}}),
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
        r#"select([])
for step in range(100):
    total = 0
    for n in range(50000):
        total += n
    select([])
"#,
    );
    worker.exchange(json!({"op":"select","handles":[]}), json!({"ok":null}));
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
        assert_eq!(frame, json!({"host":{"op":"select","handles":[]}}));
        worker.send(r#"{"ok":null}"#);
    }
    worker.send("17");
    assert_eq!(worker.recv()["result"], json!({"Ok":"17"}));
}

#[test]
fn escaped_events_fit_at_the_reply_limit_but_not_twice_in_one_wait() {
    let mut worker = Session::start();
    let mut reply = json!({"ok":{"result":"\u{1}".repeat(1024 * 1024)}}).to_string();
    // Pad inside the string to exercise the complete encoded frame ceiling.
    let padding = 6656 * 1024 - reply.len();
    reply.insert_str(reply.len() - 3, &"a".repeat(padding));
    worker.send("len(wait(1))");
    assert_eq!(worker.recv()["host"]["handle"], 1);
    worker.send(&reply);
    assert_eq!(
        worker.recv()["result"],
        json!({"Ok":(1024 * 1024 + padding).to_string()})
    );

    worker.send("try:\n    wait(2, 3, 4)\nexcept MemoryError:\n    print(wait(4))");
    for handle in [2, 3] {
        assert_eq!(worker.recv()["host"]["handle"], handle);
        worker.send(&reply);
    }
    worker.exchange(json!({"op":"wait","handle":4}), json!({"ok":{"result":42}}));
    assert_eq!(worker.recv()["printed"], "42\n");
}

#[test]
fn select_charges_dense_values_and_drains_large_frames_under_pressure() {
    let mut worker = Session::start();
    let select = json!({"op":"select","handles":[1]});
    let recover = "try:\n    select([1])\nexcept MemoryError:\n    print('caught')";
    worker.send(recover);
    worker.exchange(select.clone(), json!({"ok":[1,{"result":vec![0; 80_000]}]}));
    assert_eq!(worker.recv()["printed"], "caught\n");

    worker.send("a = 'z' * 31800000");
    assert!(worker.recv()["result"]["Ok"].is_string());
    worker.send(recover);
    let large = json!({"ok":[1,{"result":"\u{1}".repeat(1024 * 1024)}]});
    worker.exchange(select.clone(), large.clone());
    assert_eq!(worker.recv()["printed"], "caught\n");
    worker.send("try:\n    select([1])\nexcept KeyboardInterrupt:\n    print('interrupt')");
    worker.exchange(select.clone(), json!({"interrupt":true}));
    assert_eq!(worker.recv()["printed"], "interrupt\n");
    worker.send("a = None\nlen(select([1])[1]['result'])");
    worker.exchange(select, large);
    assert_eq!(worker.recv()["result"], json!({"Ok":"1048576"}));
}

#[test]
fn oversize_host_reply_retires_worker_without_waiting_for_body() {
    let mut worker = Session::start();
    worker.send("select([1])");
    assert_eq!(worker.recv(), json!({"host":{"op":"select","handles":[1]}}));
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
fn finish_and_display_fit_host_frame_at_maximum_json_expansion() {
    let mut worker = Session::start();
    worker.send("finish('\\x00' * 16384)\n'\\x00' * 16384");
    let reply = worker.recv();
    assert_eq!(reply["finish"], "\0".repeat(16384));
    assert_eq!(reply["result"]["Ok"], "\0".repeat(16384));
    assert!(serde_json::to_vec(&reply).expect("JSON outcome").len() <= 200 * 1024);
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

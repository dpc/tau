use std::io::Write;
use std::process::{Command, Stdio};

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
    let replies = run(&["print('x' * 20000)", "'y' * 20000", "17"]);
    assert!(replies[0]["result"]["Err"].is_string());
    assert!(replies[1]["result"]["Err"].is_string());
    assert_eq!(replies[2]["result"], json!({"Ok":"17"}));
}

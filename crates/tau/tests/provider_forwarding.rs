//! An ordinary Tau client inside a configured shell needs no publisher files.
mod support;

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;
use std::{fs, thread};

use serde_json::{Value, json};
use support::{bounded_runtime_tempdir, isolated_tau_command};

/// Drive the real publisher, broker, shell and a second Tau with independent
/// settings and state. Only the upstream Chat Completions service is scripted.
#[test]
fn forwarded_provider_serves_nested_exec_with_the_generated_profile() {
    let root = bounded_runtime_tempdir();
    let child = bounded_runtime_tempdir();
    let runtime = bounded_runtime_tempdir();
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))
        .expect("private runtime");
    let socket = root.path().join("upstream.sock");
    let listener = UnixListener::bind(&socket).expect("fake upstream");
    let providers = root.path().join("providers/provider-builtin");
    fs::create_dir_all(&providers).expect("provider directory");
    let profile = json!({
        "kind":"chat_completions","base_url":"http://localhost/v1","unix_socket":socket,
        "credential":{"kind":"none"},"models":[{"id":"public","context_window":128000,"max_output_tokens":2000,"compat":{"stream_options":true,"max_completion_tokens":true,"parallel_tool_calls":true}}]
    });
    fs::write(providers.join("private.json"), profile.to_string()).expect("publisher profile");
    fs::write(
        child.path().join("child.yaml"),
        "agents:\n  model: dev/public\n",
    )
    .expect("child role");
    let config = json!({
        "agents":{"model":"private/public"},
        "extensions":{
            "core-shell":{"config":{
                "forwarded_providers":["provider-builtin/dev"],
                "shell":{"command":"/bin/sh", "extra_env":{
                    "CLIENT":env!("CARGO_BIN_EXE_tau"),"TRIAL":child.path(),"TRIAL_RUNTIME":runtime.path()
                }}
            }},
            "provider-builtin":{"config":{"forward":{"dev":{
                "protocol":"chat_completions", "models":["private/public"],
                "limits":{"scope":"provider_generation","concurrent_requests":2,"max_request_bytes":1048576,"max_output_tokens":1500,"rates":[{"window":"1m","requests":10}]}
            }}}}
        }
    });
    fs::write(root.path().join("harness.yaml"), config.to_string()).expect("parent config");
    listener.set_nonblocking(true).expect("nonblocking fixture");
    let (stop, rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let mut cap = Value::Null;
        let mut received = String::new();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let body = read_request(&stream);
                    let messages = body["messages"].as_array().expect("messages");
                    let child = messages
                        .iter()
                        .any(|m| m["role"] == "user" && m.to_string().contains("forwarded-prompt"));
                    if child {
                        cap = body["max_completion_tokens"].clone();
                        answer(stream, json!({"content":"forwarded-answer"}), "stop");
                    } else if let Some(result) = messages.iter().find(|m| m["role"] == "tool") {
                        received = result.to_string();
                        answer(stream, json!({"content":"parent-answer"}), "stop");
                    } else {
                        let args = json!({"command":RUN_CLIENT});
                        answer(
                            stream,
                            json!({"tool_calls":[{"index":0,"id":"call_client","type":"function","function":{"name":"shell","arguments":args.to_string()}}]}),
                            "tool_calls",
                        );
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if rx.recv_timeout(Duration::from_millis(10))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
                Err(err) => panic!("upstream: {err}"),
            }
        }
        (cap, received)
    });
    let output = isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path())
        .env("PATH", std::env::var_os("PATH").expect("path"))
        .arg("--harness-config-dir")
        .arg(root.path())
        .args(["exec", "--ephemeral", "--timeout", "30s", "parent-prompt"])
        .output()
        .expect("run Tau");
    drop(stop);
    let (cap, received) = server.join().expect("upstream fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        received.contains("forwarded-answer"),
        "nested exec: {received}"
    );
    assert_eq!(cap, 1500);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "parent-answer"
    );
}

// Discovery is asynchronous. Keep the profile unchanged and override only the
// role through a standalone harness file, as an external client would.
const RUN_CLIENT: &str = r#"set -eu
while ! test -f "$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/dev.json"; do sleep 0.05; done
exec "$CLIENT" --harness-config-dir "$TAU_FORWARDED_CONFIG_DIR" --harness-config-file "$TRIAL/child.yaml" --harness-state-dir "$TRIAL/state" --harness-cache-dir "$TRIAL/cache" --harness-runtime-dir "$TRIAL_RUNTIME" exec --ephemeral --timeout 15s forwarded-prompt"#;

fn read_request(stream: &UnixStream) -> Value {
    stream.set_nonblocking(false).expect("blocking request");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read deadline");
    let mut reader = BufReader::new(stream);
    let mut len = None;
    for line in reader.by_ref().lines() {
        let line = line.expect("header");
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = Some(value.trim().parse().expect("content length"));
        }
    }
    let mut body = vec![0; len.expect("framed request")];
    reader.read_exact(&mut body).expect("read request");
    serde_json::from_slice(&body).expect("request body")
}

fn answer(mut stream: UnixStream, delta: Value, finish: &str) {
    let event = json!({"id":"chatcmpl-test","model":"public","object":"chat.completion.chunk","created":1,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).expect("serve completion");
}

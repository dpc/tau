//! An ordinary Tau client inside a configured shell needs no publisher files.
#[path = "provider_forwarding/blobs.rs"]
mod blobs;
mod support;

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{fs, thread};

use serde_json::{Value, json};
use support::{IsolatedTau, bounded_runtime_tempdir};
use tungstenite::handshake::server::Request;

/// Drive the real publisher, broker, shell and a second Tau with independent
/// settings and state. Only the upstream Chat Completions service is scripted.
#[test]
fn forwarded_provider_serves_nested_exec_with_the_generated_profile() {
    let root = IsolatedTau::with_home(bounded_runtime_tempdir());
    let child = bounded_runtime_tempdir();
    let socket = root.path().join("upstream.sock");
    let listener = UnixListener::bind(&socket).expect("fake upstream");
    let providers = root.path().join("providers/provider-builtin");
    fs::create_dir_all(&providers).expect("provider directory");
    let profile = json!({
        "kind":"chat_completions","base_url":"http://localhost/v1","unix_socket":socket,
        "credential":{"kind":"none"},"models":[{"id":"public","context_window":128000,"max_output_tokens":2000,"compat":{"stream_options":true,"max_completion_tokens":true,"parallel_tool_calls":true}}]
    });
    fs::write(providers.join("private.json"), profile.to_string()).expect("publisher profile");
    for (dir, name) in [
        (".agents", "personal"),
        ("ambient", "ambient"),
        ("extra", "explicit"),
        ("work/.agents", "project"),
    ] {
        let dir = child.path().join(dir);
        let skill = dir.join("skills").join(name);
        fs::create_dir_all(&skill).expect("create skill");
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} canary skill\nadvertise: true\n---\n"),
        )
        .expect("write skill");
        fs::write(dir.join("AGENTS.md"), format!("{name} canary instruction"))
            .expect("write instruction");
    }
    fs::write(
        child.path().join("work/AGENTS.md"),
        "project canary instruction",
    )
    .expect("write project instruction");
    let config = json!({
        "agents":{"model":"private/public"},
        "extensions":{
            "core-shell":{"config":{
                "forwarded_providers":["provider-builtin/dev"],
                "shell":{"command":"/bin/sh", "extra_env":{
                    "CLIENT":env!("CARGO_BIN_EXE_tau"),"TRIAL":child.path()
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
                        let context = body["messages"].to_string();
                        for marker in ["instruction", "skill"] {
                            for name in ["explicit", "project"] {
                                assert!(
                                    context.contains(&format!("{name} canary {marker}")),
                                    "missing {name} {marker}"
                                );
                            }
                            for name in ["personal", "ambient"] {
                                assert!(
                                    !context.contains(&format!("{name} canary {marker}")),
                                    "unexpected {name} {marker}"
                                );
                            }
                        }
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
    let output = root
        .command(env!("CARGO_BIN_EXE_tau"))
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

// Discovery is asynchronous. The forwarded marker alone selects isolation.
const RUN_CLIENT: &str = r#"set -eu
while ! test -f "$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/dev.json"; do sleep 0.05; done
cd "$TRIAL/work"
export HOME="$TRIAL" TAU_AGENTS_DIRS="$TRIAL/ambient" TAU_PROFILE="" TAU_ENABLE_EXTENSIONS=,
export TAU_HARNESS_CONFIG_FILE=missing.yaml TAU_HARNESS_RUNTIME_DIR=/dev/null TAU_MODEL_ALIASES='{'
exec "$CLIENT" --agents-dir ../extra --harness-config=agents.model=dev/public exec --ephemeral --timeout 15s forwarded-prompt"#;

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

// The first two execs run a shell tool to expose their projected directories
// to the test. Hold their next sampling open while driving the next Tau.
#[test]
fn chatgpt_reexports_a_persistent_tool_chain_across_three_taus() {
    chatgpt_chain(false);
}

#[test]
fn chatgpt_reexports_lite_independently_of_publisher_code_mode() {
    chatgpt_chain(true);
}

const LITE_MARKER: &str = "ws_request_header_x_openai_internal_codex_responses_lite";

fn chatgpt_chain(lite_grant: bool) {
    let root = IsolatedTau::with_home(bounded_runtime_tempdir());
    let middle = IsolatedTau::with_home(bounded_runtime_tempdir());
    let leaf = IsolatedTau::with_home(bounded_runtime_tempdir());
    let socket = root.path().join("scripted.sock");
    let listener = UnixListener::bind(&socket).expect("scripted upstream");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let providers = root.path().join("providers/provider-builtin");
    fs::create_dir_all(&providers).expect("profiles");
    let mut grant = json!({"kind":"forwarded_chatgpt","credential":{"kind":"none"},"base_url":"http://localhost/scopes/fixed/v1","unix_socket":socket,"models":["gpt-5.6-sol"]});
    if lite_grant {
        grant["lite_models"] = json!(["gpt-5.6-sol"]);
    }
    fs::write(providers.join("private.json"), grant.to_string()).expect("root profile");
    let mut directory = root.path().to_owned();
    let mut parents = Vec::new();
    let mut endpoints = vec![];
    for (home, source, export) in [
        (&root, "private", "bench"),
        (&middle, "bench", "inner"),
        (&leaf, "inner", ""),
    ] {
        let model = format!("{source}/gpt-5.6-sol");
        let mut config = json!({"agents":{"model":model}});
        let leaf_client = export.is_empty();
        let lite = leaf_client && lite_grant;
        if leaf_client {
            config["codemode"] = if lite { json!(true) } else { json!("hybrid") };
            config["agents"]["enable_tools"] = json!(["exec", "exec_command"]);
        } else {
            config["extensions"] = json!({
                "core-shell":{"config":{"forwarded_providers":[format!("provider-builtin/{export}")],"shell":{"command":"/bin/sh"}}},
                "provider-builtin":{"config":{"forward":{(export):{
                    "protocol":"chatgpt","models":[model],"limits":{"scope":"provider_generation","concurrent_requests":4,"max_request_bytes":16000000,"rates":[{"window":"1h","requests":if export=="bench"{9}else{16}}]}
                }}}}
            });
        }
        let file = home.path().join("client.yaml");
        fs::write(&file, config.to_string()).expect("Tau config");
        let child = home
            .command(env!("CARGO_BIN_EXE_tau"))
            .env("PATH", std::env::var_os("PATH").expect("PATH"))
            .arg("--harness-config-dir")
            .arg(&directory)
            .arg("--harness-config-file")
            .arg(file)
            .args(["exec", "--ephemeral", "--timeout", "45s", source])
            .stdout(Stdio::piped())
            .spawn()
            .expect("launch Tau");
        let (mut ws, key) = accept(&listener);
        let first = create(&mut ws, &key);
        assert!(first["input"].to_string().contains(source));
        let marker = if lite { json!("true") } else { Value::Null };
        assert_eq!(first["client_metadata"][LITE_MARKER], marker);
        assert_eq!(first["parallel_tool_calls"], !lite);
        let tools = if lite {
            assert!(first.get("tools").is_none());
            assert_eq!(first["input"][0]["type"], "additional_tools");
            assert_eq!(first["input"][0]["role"], "developer");
            &first["input"][0]["tools"]
        } else {
            &first["tools"]
        };
        if leaf_client {
            assert!(
                tools
                    .as_array()
                    .expect("tools")
                    .iter()
                    .any(|tool| tool["type"] == "custom" && tool["name"] == "exec")
            );
        }
        if !lite {
            let tools = tools.as_array().expect("tools");
            let shell = tools
                .iter()
                .find(|tool| tool["name"] == "exec_command")
                .expect("Codex shell function");
            assert_eq!(shell["type"], "function");
            assert_eq!(shell["parameters"]["required"], json!(["cmd"]));
            assert_eq!(shell["parameters"]["properties"]["cmd"]["type"], "string");
            assert_eq!(
                shell["parameters"]["properties"]["workdir"]["type"],
                "string"
            );
            assert!(shell["parameters"]["properties"].get("command").is_none());
            assert!(tools.iter().all(|tool| tool["name"] != "shell_command"));
        }
        let item = if lite {
            // An invalid VM name gives Lite a real custom-tool continuation
            // without requiring the optional Python worker in this fixture.
            json!({"type":"custom_tool_call","name":"exec","call_id":"call_test","input":"# tau: {\"vm_id\":\"\"}\n42"})
        } else {
            let command = if leaf_client {
                "printf leaf-tool-result".into()
            } else {
                format!(
                    r#"while ! test -f "$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/{export}.json"; do sleep 0.05; done; printf %s "$TAU_FORWARDED_CONFIG_DIR" > '{}/projection'; printf projected"#,
                    home.path().display()
                )
            };
            json!({"type":"function_call","name":"exec_command","call_id":"call_test","arguments":json!({"cmd":command}).to_string()})
        };
        event(
            &mut ws,
            json!({"type":"codex.rate_limits","private":"quota"}),
        );
        event(
            &mut ws,
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
        );
        let id = format!("resp_{source}");
        complete(&mut ws, &id);
        let second = create(&mut ws, &key);
        assert_eq!(second["previous_response_id"], id);
        assert_eq!(second["client_metadata"][LITE_MARKER], marker);
        assert!(
            second["input"]
                .as_array()
                .expect("suffix")
                .iter()
                .all(|item| item["type"] != "additional_tools")
        );
        let result = second["input"].to_string();
        if leaf_client {
            if lite {
                let output = second["input"]
                    .as_array()
                    .expect("Lite suffix")
                    .iter()
                    .find(|item| item["type"] == "custom_tool_call_output")
                    .expect("Lite custom-tool result");
                assert_eq!(output["call_id"], "call_test");
                assert!(
                    output["output"]
                        .as_str()
                        .expect("text output")
                        .contains("vm_id must contain 1 to 64 bytes"),
                    "{output}"
                );
            } else {
                assert!(result.contains("leaf-tool-result"), "{result}");
            }
            finish(child, ws);
            break;
        }
        assert!(result.contains("projected"), "{result}");
        directory = fs::read_to_string(home.path().join("projection"))
            .expect("projected root")
            .into();
        let profile: Value = serde_json::from_slice(
            &fs::read(directory.join(format!("providers/provider-builtin/{export}.json")))
                .expect("profile"),
        )
        .expect("JSON");
        assert_eq!(profile["credential"], json!({"kind":"none"}));
        assert_eq!(profile.get("lite_models"), grant.get("lite_models"));
        endpoints.push(profile["unix_socket"].as_str().expect("socket").to_owned());
        parents.push((child, ws));
    }
    assert_ne!(endpoints[0], endpoints[1]);
    for (i, endpoint) in endpoints.iter().enumerate() {
        let sample = usage(endpoint);
        assert_eq!(sample["totals"]["completed"], 3 - i, "{sample}");
        assert_eq!(sample["totals"]["input_tokens"], 7 * (3 - i));
        assert_eq!(sample["totals"]["output_tokens"], 3 * (3 - i));
    }
    check_lite_rejections(&endpoints[1], lite_grant);
    exercise_native_pair(&listener, &endpoints, lite_grant);
    cancel_blocked_create(&listener, &endpoints[0]);
    // Remove only the scripted socket: already-open pairs still work, but a
    // fresh admission through both publishers must fail without TCP fallback.
    fs::remove_file(socket).expect("unlink upstream");
    assert_eq!(
        request(&endpoints[1], probe_body())["error"]["code"],
        "server_error"
    );
    // The parent has now admitted nine creates. The middle still has room.
    let rejection = request(&endpoints[1], probe_body());
    assert_eq!(
        rejection["error"]["code"], "rate_limit_exceeded",
        "{rejection}"
    );
    assert!(
        rejection["error"]["headers"]["retry-after"]
            .as_u64()
            .expect("retry hint")
            > 0
    );
    check_upgrade_pressure(&endpoints);
    assert_eq!(usage(&endpoints[0])["totals"]["upstream_attempts"], 8);
    assert_eq!(usage(&endpoints[1])["totals"]["upstream_attempts"], 7);
    assert_eq!(
        listener
            .accept()
            .expect_err("no additional upstream")
            .kind(),
        ErrorKind::WouldBlock
    );
    for (child, ws) in parents.into_iter().rev() {
        finish(child, ws);
    }
}

type Ws = tungstenite::WebSocket<UnixStream>;
fn create(ws: &mut Ws, key: &str) -> Value {
    let body = read_json(ws);
    assert_eq!(body["type"], "response.create");
    assert_eq!(body["prompt_cache_key"], key);
    body
}
fn read_json(ws: &mut Ws) -> Value {
    loop {
        let frame = ws.read().expect("WS frame");
        if frame.is_text() {
            return serde_json::from_str(frame.to_text().expect("text")).expect("JSON");
        }
    }
}
fn event(ws: &mut Ws, event: Value) {
    ws.send(tungstenite::Message::text(event.to_string()))
        .expect("send event");
}
fn complete(ws: &mut Ws, id: &str) {
    event(
        ws,
        json!({"type":"response.completed","response":{"id":id,"usage":{"input_tokens":7,"output_tokens":3}}}),
    );
}
fn finish(child: std::process::Child, mut ws: Ws) {
    event(
        &mut ws,
        json!({"type":"response.output_text.delta","delta":"answer\n\ntau-status: done - Finished."}),
    );
    event(
        &mut ws,
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"answer\n\ntau-status: done - Finished."}]}}),
    );
    complete(&mut ws, "resp_end");
    let output = child.wait_with_output().expect("Tau output");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "answer");
}
fn usage(endpoint: &str) -> Value {
    api(endpoint, "GET", "usage")
}
fn api(endpoint: &str, method: &str, path: &str) -> Value {
    let mut stream = UnixStream::connect(endpoint).expect("usage socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("usage deadline");
    write!(
        stream,
        "{method} /tau/v1/{path} HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .expect("request");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("usage response");
    serde_json::from_str(reply.split_once("\r\n\r\n").expect("HTTP head").1).expect("usage JSON")
}
fn probe(endpoint: &str) -> Ws {
    upgrade(endpoint, "").expect("probe upgrade")
}
fn upgrade(endpoint: &str, prefix: &str) -> Result<Ws, u16> {
    use tungstenite::client::IntoClientRequest;
    let stream = UnixStream::connect(endpoint).expect("probe socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("probe deadline");
    let mut req = format!("ws://localhost{prefix}/v1/codex/responses")
        .into_client_request()
        .expect("request");
    for header in ["thread-id", "session-id"] {
        req.headers_mut()
            .insert(header, "probe".parse().expect("header"));
    }
    match tungstenite::client(req, stream) {
        Ok((ws, _)) => Ok(ws),
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
            Err(response.status().as_u16())
        }
        Err(err) => panic!("upgrade: {err}"),
    }
}
fn accept(listener: &UnixListener) -> (Ws, String) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "waiting for scripted upstream");
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("{e}"),
        }
    };
    stream.set_nonblocking(false).expect("blocking WS");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("WS deadline");
    let mut key = String::new();
    let ws = tungstenite::accept_hdr(
        stream,
        #[allow(clippy::result_large_err)]
        |req: &Request, res| {
            assert_eq!(req.uri().path(), "/scopes/fixed/v1/codex/responses");
            assert!(!req.headers().contains_key("authorization"));
            assert!(!req.headers().contains_key("chatgpt-account-id"));
            key = req.headers()["thread-id"]
                .to_str()
                .expect("thread ID")
                .to_string();
            assert_eq!(req.headers()["session-id"], key);
            Ok(res)
        },
    )
    .expect("upgrade");
    (ws, key)
}
fn probe_body() -> Value {
    json!({"type":"response.create","model":"gpt-5.6-sol","input":[],"store":false,"prompt_cache_key":"probe","client_metadata":{"originator":"tau","x-codex-routing-hint":"model=gpt-5.6-sol"}})
}
fn request(endpoint: &str, body: Value) -> Value {
    let mut ws = probe(endpoint);
    event(&mut ws, body);
    read_json(&mut ws)
}
fn check_lite_rejections(endpoint: &str, lite_grant: bool) {
    let mut body = probe_body();
    body["parallel_tool_calls"] = json!(false);
    body["input"] = json!([{"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]}]);
    assert_eq!(request(endpoint, body.clone())["status"], 400);
    body["client_metadata"][LITE_MARKER] = json!("true");
    if !lite_grant {
        assert_eq!(request(endpoint, body)["status"], 400);
        return;
    }
    for (path, value) in [
        ("/input/0/tools/0/type", json!("web_search")),
        ("/input/0/role", json!("user")),
        ("/parallel_tool_calls", json!(true)),
        ("/input", json!([])),
    ] {
        let mut invalid = body.clone();
        *invalid.pointer_mut(path).expect("field") = value;
        assert_eq!(request(endpoint, invalid)["status"], 400);
    }
    body["previous_response_id"] = json!("resp");
    body["input"][0]["tools"][0]["type"] = json!("web_search");
    assert_eq!(request(endpoint, body)["status"], 400);
}
fn exercise_native_pair(listener: &UnixListener, endpoints: &[String], lite_grant: bool) {
    let inner = &endpoints[1];
    for (field, value) in [
        ("service_tier", json!("fast")),
        ("tools", json!([{"type":"web_search"}])),
        ("prompt_cache_key", json!("mismatch")),
        (
            "client_metadata",
            json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"}),
        ),
    ] {
        let mut body = probe_body();
        body[field] = value;
        assert_eq!(request(inner, body)["status"], 400);
    }
    let mut ws = probe(inner);
    let mut warm = probe_body();
    warm["generate"] = json!(false);
    if lite_grant {
        warm["parallel_tool_calls"] = json!(false);
        warm["client_metadata"][LITE_MARKER] = json!("true");
        warm["input"] = json!([{"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]}]);
    }
    event(&mut ws, warm.clone());
    let (mut upstream, key) = accept(listener);
    assert_eq!(key, "probe");
    assert_eq!(create(&mut upstream, &key), warm);
    event(
        &mut upstream,
        json!({"type":"codex.rate_limits","private":"private"}),
    );
    complete(&mut upstream, "warm");
    assert_eq!(read_json(&mut ws)["response"]["id"], "warm");
    let mut next = probe_body();
    if lite_grant {
        next["previous_response_id"] = json!("warm");
        next["parallel_tool_calls"] = json!(false);
        next["client_metadata"][LITE_MARKER] = json!("true");
        next["input"] = json!([{"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"logs","parameters":{"type":"object"}}]}]);
    }
    event(&mut ws, next.clone());
    assert_eq!(create(&mut upstream, &key), next);
    event(
        &mut upstream,
        json!({"type":"response.failed","response":{"id":"failed","usage":{"input_tokens":5},"error":{"code":"previous_response_not_found","message":"private","headers":{"private":"private","Retry-After":"12"}}}}),
    );
    let error = read_json(&mut ws);
    assert!(!error.to_string().contains("private"));
    assert_eq!(
        error["response"]["error"]["code"],
        "previous_response_not_found"
    );
    assert_eq!(error["response"]["error"]["headers"]["retry-after"], 12);
    drop(ws);
    let mut ws = probe(inner);
    event(&mut ws, probe_body());
    let (mut upstream, key) = accept(listener);
    create(&mut upstream, &key);
    drop(ws);
    assert!(matches!(
        upstream.read(),
        Err(tungstenite::Error::Protocol(_) | tungstenite::Error::ConnectionClosed)
    ));
    for (i, endpoint) in endpoints.iter().enumerate() {
        let sample = usage(endpoint);
        assert_eq!(sample["in_flight"], 1 - i, "{sample}");
        assert_eq!(sample["totals"]["canceled"], 1);
        assert_eq!(sample["totals"]["input_samples"], 5 - i);
        assert_eq!(sample["totals"]["output_samples"], 4 - i);
    }
}

fn cancel_blocked_create(listener: &UnixListener, outer: &str) {
    let mut ws = probe(outer);
    let mut body = probe_body();
    body["input"] = json!([{"type":"message","role":"user","content":"x".repeat(2_000_000)}]);
    event(&mut ws, body);
    let (_unread, _) = accept(listener);
    let deadline = Instant::now() + Duration::from_secs(5);
    while usage(outer)["totals"]["upstream_attempts"] != 8 {
        assert!(Instant::now() < deadline, "dispatch never started");
        thread::sleep(Duration::from_millis(10));
    }
    drop(ws);
    while usage(outer)["totals"]["canceled"] != 2 {
        assert!(
            Instant::now() < deadline,
            "blocked write retained admission"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
fn check_upgrade_pressure(endpoints: &[String]) {
    let outer = &endpoints[0];
    let scope = api(outer, "POST", "scopes");
    let path = format!("scopes/{}", scope["id"].as_str().expect("scope"));
    let prefix = format!("/{path}");
    let mut scoped = upgrade(outer, &prefix).expect("scoped upgrade");
    api(outer, "DELETE", &path);
    event(&mut scoped, probe_body());
    assert_eq!(read_json(&mut scoped)["status"], 404);
    drop(scoped);
    assert_eq!(upgrade(outer, &prefix).err(), Some(404));
    // The middle Tau owns one of the 32 persistent slots. Earlier probes can
    // still own permits while their relays drain after the clients disconnect.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut held = Vec::with_capacity(31);
    while held.len() < 31 {
        match upgrade(outer, "") {
            Ok(ws) => held.push(ws),
            Err(429) => {
                assert!(
                    Instant::now() < deadline,
                    "held only {} of 31 upgrades",
                    held.len()
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(status) => panic!("unexpected probe upgrade status {status}"),
        }
    }
    assert_eq!(upgrade(outer, "").err(), Some(429));
    assert_eq!(usage(outer)["in_flight"], 1);
    let error = request(&endpoints[1], probe_body());
    assert_eq!(error["status"], 429);
    assert_eq!(error["error"]["resets_in_seconds"], 1);
}

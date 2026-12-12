//! Production Configure, Secret RPC, SDK listener and HTTP against a local
//! upstream.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Instant;

use serde_json::{Value, json};
use tau_proto::socket::{Delivery, Failure, Frame, Notice, Op, Request};
use tau_proto::{HarnessInputMessage as Input, HarnessOutputMessage as Output};
use tokio::runtime::Builder as RuntimeBuilder;

use super::meter::{Outcome, Ticket, Usage};
use super::*;

fn policy() -> Value {
    json!({"scope":"provider_generation","concurrent_requests":3,"max_request_bytes":4096,"max_output_tokens":250,"rates":[{"window":"1m","requests":3},{"window":"1h","requests":5,"output_tokens":600}]})
}
fn model() -> Value {
    json!({"id":"public","context_window":16384,"max_output_tokens":200,"compat":{"stream_options":true,"max_completion_tokens":true,"parallel_tool_calls":true}})
}

#[test]
fn overlapping_scopes_and_snapshots_never_refill_the_grant() {
    let meter = Arc::new(Mutex::new(Meter::new(
        serde_json::from_value(policy()).expect("limits"),
    )));
    let now = Instant::now();
    let control = |method, path: &str| meter.lock().expect("meter").control(method, path, now);
    let scope = || {
        control("POST", "scopes").expect("create")["id"]
            .as_str()
            .expect("id")
            .to_owned()
    };
    let a = scope();
    let b = scope();
    let admit = |id: Option<&str>, max| Ticket::admit(meter.clone(), id, "public", max);
    let first = admit(Some(&a), 200).expect("first");
    let second = admit(Some(&b), 200).expect("second");
    let third = admit(None, 200).expect("third");
    assert_eq!(control("DELETE", &format!("scopes/{a}")), Err(409));
    let path = format!("scopes/{a}/usage");
    let snapshot = control("POST", &format!("{path}/snapshot")).expect("snapshot");
    let id = snapshot["snapshot"].as_str().expect("snapshot id");
    let finish = |mut t: Ticket, n| {
        t.usage = Usage::parse(
            &json!({"prompt_tokens":10,"completion_tokens":n}),
            &serde_json::from_value(model()).expect("model"),
        );
        t.outcome = Outcome::Completed;
    };
    finish(first, 100);
    finish(second, 200);
    finish(third, 30);
    let delta = format!("{path}?since={id}");
    let sample = control("GET", &delta).expect("delta");
    assert_eq!(sample["baseline_in_flight"], 1);
    assert_eq!(sample["in_flight"], 0);
    assert_eq!(sample["totals"]["output_tokens"], 100);
    control("POST", &format!("{path}/snapshot")).expect("new baseline");
    assert_eq!(
        control("GET", &delta).expect("reusable")["totals"],
        sample["totals"]
    );
    assert_eq!(
        control("GET", &format!("scopes/{b}/usage?since={id}")),
        Err(410)
    );
    assert_eq!(
        control("GET", &format!("scopes/{b}/usage")).expect("B")["totals"]["output_tokens"],
        200
    );
    assert_eq!(
        control("GET", "usage").expect("all")["models"]["public"]["output_tokens"],
        330
    );
    control("DELETE", &format!("scopes/{a}")).expect("delete");
    assert!(admit(Some(&scope()), 1).is_err());
    assert_eq!(
        control("GET", "limits").expect("limits")["windows"][1]["remaining_output_tokens"],
        270
    );
    let expiry = now + Duration::from_secs(3601);
    let mut state = meter.lock().expect("meter");
    assert_eq!(
        state
            .control("GET", "limits", now + Duration::from_secs(61))
            .expect("short rollover")["windows"][0]["remaining_requests"],
        3
    );
    assert_eq!(
        state
            .control("GET", "limits", expiry)
            .expect("long rollover")["windows"][1]["remaining_output_tokens"],
        600
    );
    assert_eq!(state.control("GET", &delta, expiry), Err(404));
}

struct Peer {
    reader: tau_proto::HarnessInputReader<UnixStream>,
    writer: tau_proto::HarnessOutputWriter<UnixStream>,
    listener: u64,
    key: String,
}
impl Peer {
    fn send(&mut self, msg: Output) {
        self.writer.write_message(&msg).expect("write");
        self.writer.flush().expect("flush");
    }
    fn deliver(&mut self, endpoint: u64, notice: Notice) {
        self.send(Output::Socket(Box::new(Delivery { endpoint, notice })));
    }
    fn next(&mut self) -> Request {
        loop {
            match self.reader.read_message().expect("read").expect("live") {
                Input::Socket(r) if r.op == Op::Close && r.endpoint != self.listener => continue,
                Input::Socket(r) => return *r,
                Input::ExtensionDataRequest(req) => {
                    assert_eq!(req.scope, tau_proto::ExtensionDataScope::Secret);
                    let contents = json!({"version":0,"kind":"api_key","value":self.key})
                        .to_string()
                        .into_bytes();
                    self.send(Output::ExtensionDataResult(Box::new(
                        tau_proto::ExtensionDataResult {
                            request_id: req.request_id,
                            result: ExtensionDataResultPayload::Ok {
                                value: tau_proto::ExtensionDataValue::ReadFile { contents },
                            },
                        },
                    )));
                }
                Input::Ready(_) | Input::Hello(_) | Input::Subscribe(_) if self.listener == 0 => (),
                Input::Emit(emit)
                    if self.listener == 0
                        && matches!(*emit.event, tau_proto::Event::ProviderModelsDeclared(_)) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }
    fn start(path: &std::path::Path) -> Self {
        let (host, client) = UnixStream::pair().expect("pair");
        host.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("deadline");
        std::thread::spawn(move || {
            crate::run(client.try_clone().expect("clone"), client).expect("run")
        });
        let mut p = Self {
            reader: tau_proto::HarnessInputReader::new(host.try_clone().expect("clone")),
            writer: tau_proto::HarnessOutputWriter::new(host),
            listener: 0,
            key: "upstream-only".into(),
        };
        let config = json!({"forward":{"dev":{"protocol":"chat_completions","models":["private/public"],"limits":policy()}}});
        let profile = json!({"kind":"chat_completions","base_url":"http://localhost/route/v1","unix_socket":path,"models":[model(),{"id":"hidden"}],"credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef"}});
        p.send(Output::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            tool_prefix: None,
            config: tau_proto::CborValue::serialized(&config).expect("config"),
            instance_name: tau_proto::ExtensionName::parse("provider-builtin").expect("instance"),
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Box::new(BTreeMap::from([(
                "private.json".into(),
                profile.to_string().into_bytes(),
            )])),
        }));
        assert_eq!(p.next().op, Op::Activate);
        p.deliver(0, Notice::Active);
        let listen = p.next();
        let Op::Listen { name, descriptor } = listen.op else {
            panic!("listener")
        };
        assert_eq!(name, "tau-provider-dev");
        let info: ChatDescriptor = serde_json::from_slice(&descriptor).expect("public descriptor");
        assert_eq!(info.models.len(), 1);
        assert_eq!(info.models[0].max_output_tokens, 200);
        let text = String::from_utf8(descriptor).expect("json");
        for private in ["private", "hidden", "upstream-only", "unix_socket", "route"] {
            assert!(!text.contains(private));
        }
        p.listener = listen.endpoint;
        p.deliver(p.listener, Notice::Ready(1));
        p
    }
    fn open(&mut self, method: &str, path: &str, body: &str) -> u64 {
        self.deliver(self.listener, Notice::Offer(2));
        let r = self.next();
        assert_eq!(r.op, Op::Accept { offer: 2 });
        self.deliver(r.endpoint, Notice::Ready(3));
        let req = format!(
            "{method} /{path} HTTP/1.1\r\nHost: attacker\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        self.deliver(r.endpoint, Notice::Stream(Frame::Data(req.into_bytes())));
        assert_eq!(self.next().op, Op::Stream(Frame::Consumed));
        r.endpoint
    }
    fn request(&mut self, method: &str, path: &str, body: &str) -> String {
        let id = self.open(method, path, body);
        self.deliver(id, Notice::Stream(Frame::Fin));
        let mut out = vec![];
        loop {
            let req = self.next();
            assert_eq!(req.endpoint, id);
            match req.op {
                Op::Stream(Frame::Data(bytes)) => {
                    out.extend(bytes);
                    self.deliver(id, Notice::Stream(Frame::Consumed));
                }
                Op::Stream(Frame::Fin) => return String::from_utf8(out).expect("response"),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    fn api(&mut self, method: &str, path: &str) -> Value {
        let response = self.request(method, &format!("tau/v1/{path}"), "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        serde_json::from_str(response.split_once("\r\n\r\n").expect("headers").1).expect("json")
    }
}
fn upstream(listener: UnixListener) -> Value {
    let mut conn = BufReader::new(listener.accept().expect("accept").0);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(conn.read_line(&mut headers).expect("read"), 0);
    }
    assert!(headers.starts_with("POST /route/v1/chat/completions "));
    assert!(headers.contains("authorization: Bearer upstream-only"));
    assert!(!headers.contains("attacker"));
    let size = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("length")
        .parse()
        .expect("size");
    let mut bytes = vec![0; size];
    conn.read_exact(&mut bytes).expect("body");
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}],\"internal\":\"private\"}\r\n\r\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\ndata: [DONE]\n\n"
    );
    write!(conn.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nX-Account: private\r\n\r\n{body}",body.len()).expect("send");
    serde_json::from_slice(&bytes).expect("request")
}
#[test]
fn named_service_mediates_function_calls_and_pins_secret_generation() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("upstream");
    let listener = UnixListener::bind(&path).expect("bind");
    let mut peer = Peer::start(&path);
    let models = peer.request("GET", "v1/models", "");
    assert!(models.contains("public"));
    assert!(!models.contains("hidden"));
    let scope = peer.api("POST", "scopes");
    let id = scope["id"].as_str().expect("scope");
    let path = format!("scopes/{id}/v1/chat/completions");
    let mut body = json!({"model":"public","stream":true,"messages":[{"role":"user","content":[{"type":"text","text":"hello"}]},{"role":"assistant","content":null,"tool_calls":[{"id":"a","type":"function","function":{"name":"lookup","arguments":"{}"}}]},{"role":"tool","tool_call_id":"a","content":"result"}],"stream_options":{"include_usage":true},"tools":[{"type":"function","function":{"name":"lookup","parameters":{}}}],"tool_choice":"auto","parallel_tool_calls":true});
    for (key, value) in [
        ("stream", json!(false)),
        ("max_completion_tokens", json!(201)),
        ("model", json!("hidden")),
        ("tools", json!([{"type":"web_search"}])),
        ("extra", json!(true)),
    ] {
        let mut bad = body.clone();
        bad[key] = value;
        assert!(
            peer.request("POST", &path, &bad.to_string())
                .starts_with("HTTP/1.1 400")
        );
    }
    let worker = std::thread::spawn(move || upstream(listener));
    let response = peer.request("POST", &path, &body.to_string());
    assert!(response.contains("[DONE]"), "{response}");
    assert!(response.contains("lookup"));
    assert!(!response.contains("private"));
    body["max_completion_tokens"] = 200.into();
    assert_eq!(worker.join().expect("upstream"), body);
    let usage = peer.api("GET", &format!("scopes/{id}/usage"));
    let counts = &usage["totals"];
    assert_eq!(counts["upstream_attempts"], 1);
    assert_eq!(counts["rejected"], 5);
    assert_eq!(counts["output_tokens"], 30);
    assert_eq!(counts["cached_input_tokens"], 4);
    assert_eq!(counts["completed"], 1);
    peer.key = "rotated".into();
    peer.open("POST", &path, &body.to_string());
    loop {
        let req = peer.next();
        if req.endpoint == peer.listener {
            assert_eq!(req.op, Op::Close);
            break;
        }
    }
}

#[test]
fn lost_consumer_cancels_upstream_without_refunding_or_replaying() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("upstream");
    let listener = UnixListener::bind(&path).expect("bind");
    let mut peer = Peer::start(&path);
    let body =
        json!({"model":"public","stream":true,"messages":[{"role":"user","content":"hello"}]})
            .to_string();
    let first = peer.open("POST", "v1/chat/completions", &body);
    // Answer the Secret read while admitting independent management traffic.
    let deadline = Instant::now() + Duration::from_secs(5);
    while peer.api("GET", "usage")["totals"]["upstream_attempts"] != 1 {
        assert!(Instant::now() < deadline, "upstream never dispatched");
    }
    peer.deliver(first, Notice::Stream(Frame::Fin));
    // A rejected offer must leave the current listener and request intact.
    peer.deliver(peer.listener, Notice::Offer(9));
    let offer = peer.next();
    assert_eq!(offer.op, Op::Accept { offer: 9 });
    peer.deliver(offer.endpoint, Notice::Closed(Failure::Limit));
    let baseline = peer.api("POST", "usage/snapshot");
    let (mut upstream, _) = listener.accept().expect("upstream request");
    upstream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("deadline");
    let mut bytes = [0; 4096];
    assert!(upstream.read(&mut bytes).expect("request") > 0);
    peer.deliver(first, Notice::Closed(Failure::Reset));
    let mut rest = vec![];
    upstream.read_to_end(&mut rest).expect("canceled");
    let usage = peer.api(
        "GET",
        &format!("usage?since={}", baseline["snapshot"].as_str().expect("id")),
    );
    assert_eq!(usage["baseline_in_flight"], 1);
    assert_eq!(usage["totals"]["canceled"], 1);
    let worker = std::thread::spawn(move || {
        for response in [
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://localhost/hidden\r\nContent-Length: 6\r\n\r\nsecret",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ] {
            let mut conn = listener.accept().expect("accept").0;
            let mut data = vec![];
            while !data.ends_with(b"}") {
                let mut buf = [0; 4096];
                let n = conn.read(&mut buf).expect("request");
                assert_ne!(n, 0);
                data.extend_from_slice(&buf[..n]);
            }
            conn.write_all(response.as_bytes()).expect("reply");
        }
    });
    let response = peer.request("POST", "v1/chat/completions", &body);
    assert!(response.starts_with("HTTP/1.1 502"));
    assert!(!response.contains("secret"));
    assert!(
        peer.request("POST", "v1/chat/completions", &body)
            .contains("[DONE]")
    );
    worker.join().expect("fake upstream");
    let response = peer.request("POST", "v1/chat/completions", &body);
    assert!(response.starts_with("HTTP/1.1 429"));
    assert!(response.contains("Retry-After:"));
    assert_eq!(
        peer.api("GET", "limits")["windows"][1]["remaining_output_tokens"],
        0
    );
    let totals = &peer.api("GET", "usage")["totals"];
    assert_eq!(totals["upstream_attempts"], 3);
    assert!(totals.get("usage_samples").is_none());
}

#[test]
fn export_honors_effective_tool_and_effort_policy() {
    let settings = json!({"kind":"chat_completions","credential":{"kind":"none"},"base_url":"https://api.openai.com/v1","models":[{"id":"gpt-6.1-sol"},{"id":"qwen4:35b-a3b"}],"compat":ChatCompletionsCompat::openai_defaults()});
    let profiles = crate::validate_configure_settings(&BTreeMap::from([(
        "p.json".into(),
        settings.to_string().into_bytes(),
    )]))
    .expect("profiles");
    let export = Export {
        protocol: "chat_completions".into(),
        models: vec!["p/gpt-6.1-sol".into(), "p/qwen4:35b-a3b".into()],
        limits: serde_json::from_value(policy()).expect("policy"),
    };
    let plan = plan("dev", export, &profiles).expect("valid export");
    let public: ChatDescriptor = serde_json::from_slice(&plan.descriptor).expect("descriptor");
    assert!(public.models[0].supported_tool_types.is_empty());
    assert_eq!(public.models[0].compat["tool_choice"], false);
    let mut body =
        json!({"messages":[{"role":"user","content":"test"}],"stream":true,"tool_choice":"auto"});
    assert!(request::validate(body.clone(), &plan.route.models["gpt-6.1-sol"]).is_none());
    let qwen = &plan.route.models["qwen4:35b-a3b"];
    body["reasoning_effort"] = json!("medium");
    assert!(request::validate(body.clone(), qwen).is_none());
    body["reasoning_effort"] = json!("xhigh");
    assert!(request::validate(body, qwen).is_some());
}

#[test]
fn malformed_known_sse_fields_do_not_smuggle_diagnostics_or_synthesize_done() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("upstream");
    let listener = UnixListener::bind(&path).expect("bind");
    let mut peer = Peer::start(&path);
    let body =
        json!({"model":"public","stream":true,"messages":[{"role":"user","content":"hello"}]})
            .to_string();
    let worker = std::thread::spawn(move || {
        for event in [
            json!({"choices":[{"delta":{"content":{"private":"account"}},"finish_reason":"stop"}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"completion_tokens":["private"]}}),
        ] {
            let mut conn = listener.accept().expect("accept").0;
            let mut data = vec![];
            while !data.ends_with(b"}") {
                let mut buf = [0; 4096];
                let n = conn.read(&mut buf).expect("request");
                assert_ne!(n, 0);
                data.extend_from_slice(&buf[..n]);
            }
            write!(conn,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\ndata: [DONE]\n\n").expect("reply");
        }
    });
    for _ in 0..2 {
        let response = peer.request("POST", "v1/chat/completions", &body);
        assert!(!response.contains("private"));
        assert!(!response.contains("[DONE]"));
    }
    worker.join().expect("fake upstream");
    assert_eq!(peer.api("GET", "usage")["totals"]["failed"], 2);
}

fn native_export(models: Value) -> Export {
    serde_json::from_value(json!({"protocol":"chatgpt", "models":models, "limits":{
        "scope":"provider_generation", "concurrent_requests":1, "max_request_bytes":16000000,
        "rates":[{"window":"1m","requests":2}]
    }}))
    .expect("export")
}

#[test]
fn nested_publisher_preserves_scoped_upstream_and_meters_each_create() {
    let settings = json!({"kind":"forwarded_chatgpt","credential":{"kind":"none"},
        "unix_socket":"/parent/socket", "base_url":"http://localhost/scopes/parent-1/v1",
        "models":["gpt-5.6-sol"]});
    let mut profiles = crate::validate_configure_settings(&BTreeMap::from([(
        "outer.json".into(),
        settings.to_string().into_bytes(),
    )]))
    .expect("profiles");
    let observations =
        crate::hydrate_profile_credentials_with(&mut profiles, |_| panic!("keyless"));
    let plan = |export| {
        chatgpt::plan(
            "inner",
            export,
            &profiles,
            Some(&observations),
            Default::default(),
        )
    };
    for models in [
        json!([]),
        json!(["outer/gpt-5.3-codex"]),
        json!(["outer/gpt-5.6-sol", "other/gpt-5.6-sol"]),
        json!(["outer/gpt-5.6-sol", "outer/gpt-5.6-sol"]),
    ] {
        assert!(plan(native_export(models)).is_none());
    }
    let export = || native_export(json!(["outer/gpt-5.6-sol"]));
    let mut invalid = export();
    invalid.limits.max_output_tokens = Some(100);
    assert!(plan(invalid).is_none());
    let mut invalid = export();
    invalid.limits = serde_json::from_value(json!({"scope":"provider_generation", "concurrent_requests":1,"max_request_bytes":42,"rates":[{"window":"1h","requests":5,"output_tokens":1000}]})).expect("limits");
    assert!(plan(invalid).is_none());
    let (plan, Binding::Fixed(None)) = plan(export()).expect("keyless route") else {
        panic!("account binding")
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&plan.descriptor).expect("descriptor"),
        json!({"version":1,"protocol":"chatgpt","models":["gpt-5.6-sol"]})
    );
    let route = plan.route;
    let name = "gpt-5.6-sol";
    let resolved = RuntimeBuilder::new_current_thread()
        .build()
        .expect("runtime")
        .block_on(route.resolve(name))
        .expect("local");
    assert_eq!(
        resolved.config.base_url(),
        "http://localhost/scopes/parent-1/v1"
    );
    assert!(resolved.generation.is_none());
    let control = |method, path: &str| {
        route
            .meter
            .lock()
            .expect("meter")
            .control(method, path, Instant::now())
            .expect("management")
    };
    let scope = control("POST", "scopes");
    let id = scope["id"].as_str().expect("local scope");
    let admit = |bytes| route.admit(Some(id), name, bytes);
    assert!(matches!(admit(16_000_001), Err((413, None))));
    let mut first = admit(16_000_000).expect("first");
    first.dispatch();
    assert!(matches!(admit(1), Err((429, Some(1)))));
    first.responses(
        &json!({"input_tokens":30,"input_tokens_details":{"cached_tokens":8},"output_tokens":12,"output_tokens_details":{"reasoning_tokens":4}}),
    );
    first.outcome = Outcome::Completed;
    drop(first);
    let mut second = admit(2).expect("another create");
    second.dispatch();
    second.responses(&json!({"input_tokens":10,"input_tokens_details":{"cached_tokens":3},"output_tokens_details":"invalid"}));
    drop(second);
    assert!(matches!(admit(3), Err((429, Some(_)))));
    let usage = control("GET", &format!("scopes/{id}/usage"));
    let totals = &usage["totals"];
    assert_eq!(usage["in_flight"], 0);
    for (key, count) in [
        ("admitted", 2),
        ("rejected", 3),
        ("upstream_attempts", 2),
        ("canceled", 1),
        ("usage_samples", 1),
        ("input_samples", 2),
        ("output_samples", 1),
        ("input_tokens", 40),
        ("output_tokens", 12),
        ("cached_input_tokens", 11),
        ("reasoning_tokens", 4),
    ] {
        assert_eq!(totals[key], count, "{key}");
    }
    control("DELETE", &format!("scopes/{id}"));
    assert!(matches!(admit(1), Err((404, None))));
}

#[test]
fn publisher_joins_refresh_and_retires_sockets_before_account_replacement() {
    use std::task::{Context, Poll, Waker};

    use crate::openai_tests::{cache_refresh_admission_tests as fixture, chatgpt_auth};
    fixture::with_runtime(|runtime| {
        let handle = runtime.handle();
        let profiles = crate::profiles_with_chatgpt_auth(chatgpt_auth());
        let provider = ProviderName::new("chatgpt");
        let observations = BTreeMap::from([(
            provider.clone(),
            CredentialObservation::Contents(blake3::hash(b"initial")),
        )]);
        let (plan, binding) = chatgpt::plan(
            "bench",
            native_export(json!(["chatgpt/gpt-5.6-sol"])),
            &profiles,
            Some(&observations),
            runtime.state().configuration.exports.runtime.clone(),
        )
        .expect("root");
        let (stop, stopped) = watch::channel(false);
        runtime
            .state_mut()
            .configuration
            .exports
            .leases
            .push(Lease {
                provider: provider.clone(),
                binding,
                stop,
            });
        let mut cx = Context::from_waker(Waker::noop());
        let (id, _) = fixture::request(runtime);
        let held = fixture::reply(id, true);
        let payload = held.result.clone();
        runtime
            .state_mut()
            .handle_extension_data_result(held)
            .expect("refresh read");
        let mut resolve = Box::pin(plan.route.resolve("gpt-5.6-sol"));
        assert!(resolve.as_mut().poll(&mut cx).is_pending());
        runtime
            .state_mut()
            .drain_worker_messages(&handle)
            .expect("read");
        let id = runtime
            .state()
            .credential_admission
            .admissions
            .back()
            .expect("publisher")
            .request_id
            .clone()
            .expect("read");
        runtime
            .state_mut()
            .handle_extension_data_result(tau_proto::ExtensionDataResult {
                request_id: id,
                result: payload,
            })
            .expect("publisher read");
        let state = &runtime.state().credential_admission;
        assert_eq!(state.oauth_refreshes.len(), 1);
        let (key, flight) = state.oauth_refreshes.iter().next().expect("flight");
        assert_eq!(
            state
                .admissions
                .iter()
                .filter(|a| a.oauth_refresh.as_ref() == Some(key))
                .count(),
            2
        );
        let (key, owner) = (key.clone(), flight.owner);
        runtime
            .state_mut()
            .cancel_pending_cache_refresh(&"pcr-admission".parse().expect("id"), &handle)
            .expect("cancel maintenance");
        runtime
            .state_mut()
            .handle_prompt_oauth_refresh_finished(key, owner, Ok(fixture::rotated()))
            .expect("refresh");
        let cas = runtime
            .state()
            .credential_admission
            .oauth_rpcs
            .keys()
            .next()
            .expect("CAS")
            .clone();
        runtime
            .state_mut()
            .handle_extension_data_result(tau_proto::ExtensionDataResult {
                request_id: cas,
                result: ExtensionDataResultPayload::Ok {
                    value: tau_proto::ExtensionDataValue::CompareAndSwapFile,
                },
            })
            .expect("CAS");
        assert!(resolve.as_mut().poll(&mut cx).is_pending());
        let reload = runtime
            .state()
            .credential_admission
            .oauth_rpcs
            .keys()
            .next()
            .expect("reload")
            .clone();
        runtime
            .state_mut()
            .handle_extension_data_result(fixture::reply(reload, false))
            .expect("reload");
        runtime
            .state_mut()
            .drain_prompt_admissions(&handle)
            .expect("admit");
        let Poll::Ready(Some(resolved)) = resolve.as_mut().poll(&mut cx) else {
            panic!("credential decision")
        };
        assert_eq!(resolved.config.model_id(), "gpt-5.6-sol");
        verify_handshake(resolved.config);
        let generation = resolved.generation.expect("authenticated");
        assert!(!generation.has_changed().expect("open"));
        // An async read can sit in the SDK while a synchronous quota read
        // observes newer credentials. Neither the delayed reply nor draining
        // its admission may re-install the earlier generation.
        for (replace_account, timeout) in [(false, false), (false, true), (true, false)] {
            let mut delayed = Box::pin(plan.route.resolve("gpt-5.6-sol"));
            assert!(delayed.as_mut().poll(&mut cx).is_pending());
            runtime
                .state_mut()
                .drain_worker_messages(&handle)
                .expect("read");
            let state = runtime.state_mut();
            let id = state
                .credential_admission
                .admissions
                .back()
                .expect("publisher")
                .request_id
                .clone()
                .expect("read");
            let mut auth = chatgpt_auth();
            if replace_account {
                auth.account_id = Some("other".into());
            }
            state.configuration.exports.observe_sync(
                Some(&provider),
                &crate::profiles_with_chatgpt_auth(auth),
                &observations,
                &state.credential_admission,
            );
            assert_eq!(*stopped.borrow(), replace_account);
            if timeout {
                state
                    .worker_tx
                    .send(crate::WorkerMessage::PromptCredentialRpcTimedOut { request_id: id })
                    .expect("timeout");
                state.drain_worker_messages(&handle).expect("timeout");
            } else {
                state
                    .handle_extension_data_result(fixture::reply(id, true))
                    .expect("deferred");
            }
            state.drain_prompt_admissions(&handle).expect("drain");
            assert!(matches!(delayed.as_mut().poll(&mut cx), Poll::Ready(None)));
            assert!(state.credential_admission.oauth_refreshes.is_empty());
            if !replace_account {
                assert!(generation.has_changed().expect("retire old pair"));
                assert_eq!(*generation.borrow(), blake3::hash(b"initial"));
            } else {
                assert!(generation.has_changed().is_err());
            }
        }
    });
}

fn verify_handshake(config: tau_provider_codex::ResolvedConfig) {
    use std::net::TcpListener;

    use tungstenite::handshake::server::Request as WsRequest;
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let url = format!(
        "http://{}/backend-api",
        listener.local_addr().expect("addr")
    );
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("handshake");
        tungstenite::accept_hdr(
            stream,
            #[allow(clippy::result_large_err)]
            |req: &WsRequest, res| {
                assert_eq!(req.uri().path(), "/backend-api/codex/responses");
                assert_eq!(req.headers()["authorization"], "Bearer access");
                assert_eq!(req.headers()["chatgpt-account-id"], "account");
                assert_eq!(req.headers()["thread-id"], "leaf");
                assert_eq!(req.headers()["session-id"], "leaf");
                Ok(res)
            },
        )
        .expect("WS");
    });
    RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(tau_provider_codex::relay::connect(
            &config.with_test_base_url(url),
            "leaf",
            &OutboundNetworkPolicy::from_environment(Default::default(), None),
        ))
        .expect("dial");
    server.join().expect("server");
}

//! Run the native publisher with real SDK credit, a controlled credential
//! reply and a loopback-only WebSocket peer.
use std::io::{BufRead, BufReader, Cursor, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;

use serde_json::{Value, json};
use tau_client::{ExtensionBuilder, TauExtension, TauExtensionRunner};
use tau_proto::socket::{Delivery, Frame, Notice, Op};
use tau_proto::{HarnessInputMessage as Input, HarnessOutputMessage as Output};
use tungstenite::handshake::server::Request as WsRequest;
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

use super::*;

const WAIT: Duration = Duration::from_secs(5);
const DONE: &str = r#"{"type":"response.completed","response":{"id":"r1"}}"#;

struct Extension;
impl TauExtension for Extension {
    type State = ();
    fn name(&self) -> &'static str {
        "fixture"
    }
    fn register(self, _: &mut ExtensionBuilder<()>) {}
}

struct Pair {
    reader: tau_proto::HarnessInputReader<UnixStream>,
    writer: tau_proto::HarnessOutputWriter<UnixStream>,
    endpoint: u64,
    service: Arc<Service>,
    generation: watch::Sender<blake3::Hash>,
    requests: mpsc::Receiver<WorkerMessage>,
    listener: TcpListener,
}

fn encode(text: &str) -> Vec<u8> {
    let mut data = Cursor::new(Vec::new());
    WebSocket::from_raw_socket(&mut data, Role::Client, None)
        .send(Message::text(text.to_owned()))
        .expect("encode");
    data.into_inner()
}

impl Pair {
    fn op(&mut self) -> Op {
        loop {
            match self
                .reader
                .read_message()
                .expect("broker read")
                .expect("live")
            {
                Input::Socket(r) => {
                    if self.endpoint == 0 {
                        self.endpoint = r.endpoint;
                    }
                    assert_eq!(r.endpoint, self.endpoint);
                    return r.op;
                }
                Input::Hello(_) | Input::Subscribe(_) | Input::Ready(_) => (),
                other => panic!("unexpected input {other:?}"),
            }
        }
    }
    fn deliver(&mut self, notice: Notice) {
        self.writer
            .write_message(&Output::Socket(Box::new(Delivery {
                endpoint: self.endpoint,
                notice,
            })))
            .expect("deliver");
        self.writer.flush().expect("flush");
    }
    fn frame(&mut self, frame: Frame) {
        self.deliver(Notice::Stream(frame));
    }
    fn upload(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(tau_proto::socket::CHUNK) {
            self.frame(Frame::Data(chunk.to_vec()));
            assert_eq!(self.op(), Op::Stream(Frame::Consumed));
        }
    }
    fn data(&mut self) -> Vec<u8> {
        let Op::Stream(Frame::Data(bytes)) = self.op() else {
            panic!("expected data")
        };
        bytes
    }
    fn event(&mut self) -> String {
        let mut bytes = self.data();
        self.frame(Frame::Consumed);
        // Small frames may straddle bridge reads.
        while bytes.len() < 2
            || bytes.len()
                < match bytes[1] {
                    126 if bytes.len() < 4 => 4,
                    126 => 4 + usize::from(u16::from_be_bytes([bytes[2], bytes[3]])),
                    n => 2 + usize::from(n),
                }
        {
            bytes.extend(self.data());
            self.frame(Frame::Consumed);
        }
        WebSocket::from_raw_socket(Cursor::new(bytes), Role::Client, None)
            .read()
            .expect("frame")
            .into_text()
            .expect("text")
            .to_string()
    }
    fn create(&mut self) -> Request {
        self.submit(r#"{"type":"response.create","model":"gpt-5.6-sol","store":false,"prompt_cache_key":"leaf","input":[],"client_metadata":{"originator":"tau","x-codex-routing-hint":"model=gpt-5.6-sol"}}"#)
    }
    fn submit(&mut self, text: &str) -> Request {
        self.upload(&encode(text));
        let WorkerMessage::Forward(req) = self.requests.recv_timeout(WAIT).expect("resolve") else {
            panic!("request")
        };
        req
    }
    fn release(&self, req: Request) {
        let config = tau_provider_codex::resolved_config_for_provider_model(
            &req.model.provider,
            &req.model.model,
            tau_provider_codex::ResolvedCredentials::new(
                "synthetic".into(),
                Some("account".into()),
            ),
            crate::CodexMode::Standard,
        )
        .with_test_base_url(format!(
            "http://{}/backend-api",
            self.listener.local_addr().expect("addr")
        ));
        assert!(
            req.reply
                .send(Resolved {
                    config,
                    generation: Some(req.generation)
                })
                .is_ok()
        );
    }
    fn connect(&self) -> TcpStream {
        self.listener
            .set_nonblocking(true)
            .expect("nonblocking upstream listener");
        let deadline = Instant::now() + WAIT;
        let socket = loop {
            match self.listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "timed out waiting for upstream dial");
                    std::thread::sleep(remaining.min(Duration::from_millis(5)));
                }
                Err(error) => panic!("accept upstream dial: {error}"),
            }
        };
        socket
            .set_nonblocking(false)
            .expect("blocking upstream socket");
        socket.set_read_timeout(Some(WAIT)).expect("timeout");
        socket
    }
    fn start(&mut self) -> WebSocket<TcpStream> {
        let req = self.create();
        self.release(req);
        let mut ws = tungstenite::accept(self.connect()).expect("upgrade");
        assert!(ws.read().expect("first create").is_text());
        ws
    }
    fn reset(&mut self) {
        // The writer may observe duplex EOF before the reset guard runs.
        // Without reciprocal FIN the only way out promptly is an abort.
        let next = self.op();
        if next == Op::Stream(Frame::Fin) {
            assert_eq!(self.op(), Op::Close);
        } else {
            assert_eq!(next, Op::Close);
        }
        assert_eq!(self.service.pairs.available_permits(), 1);
    }
    fn totals(&self) -> Value {
        let Destination::Native(route) = &self.service.route else {
            panic!("native")
        };
        route
            .meter
            .lock()
            .expect("meter")
            .control("GET", "usage", Instant::now())
            .expect("usage")["totals"]
            .clone()
    }
}

fn with_pair(test: impl FnOnce(&mut Pair)) {
    with_raw_pair("Thread-Id: leaf\r\nSession-Id: leaf\r\n", vec![], test);
}

fn with_raw_pair(
    headers: &str,
    lite_models: Vec<tau_proto::ModelName>,
    test: impl FnOnce(&mut Pair),
) {
    let (host, client) = UnixStream::pair().expect("pair");
    host.set_read_timeout(Some(WAIT)).expect("deadline");
    let mut writer = tau_proto::HarnessOutputWriter::new(host.try_clone().expect("clone"));
    writer
        .write_message(&Output::Configure(tau_proto::Configure {
            blob_limits: Default::default(),
            purpose: Default::default(),
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            config: tau_proto::CborValue::Map(Vec::new()),
            instance_name: "fixture".parse().expect("name"),
            tool_prefix: None,
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("flush");
    let runtime = TauExtensionRunner::new(Extension)
        .start_manual_loop(client.try_clone().expect("clone"), client, ())
        .expect("runtime");
    let (tx, requests) = mpsc::channel();
    let (generation, pin) = watch::channel(blake3::hash(b"initial"));
    let limits=serde_json::from_value(json!({"scope":"provider_generation","concurrent_requests":1,"max_request_bytes":16000000,"rates":[{"window":"1m","requests":2}]})).expect("limits");
    let route = Native {
        source: Source::Root(pin, Arc::new(OnceLock::from((tx, runtime.waker())))),
        models: BTreeMap::from([(
            "gpt-5.6-sol".into(),
            "chatgpt/gpt-5.6-sol".parse().expect("model"),
        )]),
        lite_models,
        bytes: 16000000,
        meter: Arc::new(Mutex::new(Meter::new(limits))),
        pending: Arc::new(Semaphore::new(1)),
    };
    let (stop, rx) = watch::channel(false);
    let service = Arc::new(Service {
        route: Destination::Native(route),
        pairs: Semaphore::new(1),
        secret: None,
        stop,
        network: Arc::new(OutboundNetworkPolicy::from_environment(
            Default::default(),
            None,
        )),
    });
    let mut pair = Pair {
        reader: tau_proto::HarnessInputReader::new(host),
        writer,
        endpoint: 0,
        service: service.clone(),
        generation,
        requests,
        listener: TcpListener::bind("127.0.0.1:0").expect("loopback"),
    };
    let sockets = runtime.handle().sockets().expect("sockets");
    let worker =
        std::thread::spawn(move || http::serve(sockets, "fixture".into(), vec![], service, rx));
    assert_eq!(pair.op(), Op::Activate);
    pair.deliver(Notice::Active);
    assert!(matches!(pair.op(), Op::Listen { .. }));
    pair.deliver(Notice::Ready(1));
    pair.deliver(Notice::Offer(2));
    pair.endpoint = 0;
    assert_eq!(pair.op(), Op::Accept { offer: 2 });
    pair.deliver(Notice::Ready(3));
    pair.upload(format!("GET /v1/codex/responses HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{headers}\r\n").as_bytes());
    assert!(pair.data().starts_with(b"HTTP/1.1 101"));
    pair.frame(Frame::Consumed);
    test(&mut pair);
    pair.service.stop.send_replace(true);
    worker.join().expect("publisher").expect("serve");
    drop(pair);
    let _ = runtime.finish();
}

#[test]
fn relay_rotation_interrupts_backpressured_partial_turn() {
    with_pair(|pair| {
        let mut ws = pair.start();
        ws.send(Message::text(
            json!({"type":"response.output_text.delta","delta":"x".repeat(256*1024)}).to_string(),
        ))
        .expect("partial");
        assert!(!pair.data().is_empty());
        pair.generation.send_replace(blake3::hash(b"rotated"));
        pair.reset();
        assert_eq!(pair.totals()["canceled"], 1);
    });
}

#[test]
fn relay_idle_close_drains_completion_and_returns_upload_credit() {
    with_pair(|pair| {
        let mut ws = pair.start();
        ws.send(Message::text(r#"{"type":"response.created"}"#))
            .expect("first");
        let _held = pair.data();
        let upload = encode(&json!({
            "type":"response.create", "model":"gpt-5.6-sol", "store":false,
            "prompt_cache_key":"leaf", "input":[{"type":"message","content":"x".repeat(256*1024)}],
            "client_metadata":{"originator":"tau","x-codex-routing-hint":"model=gpt-5.6-sol"}
        }).to_string());
        pair.upload(&upload[..1024]);
        ws.send(Message::text(DONE)).expect("complete");
        ws.close(None).expect("close");
        // The peer must retire upstream while broker output is still blocked.
        let mut eof = [0];
        assert_eq!(
            std::io::Read::read(ws.get_mut(), &mut eof).expect("upstream EOF"),
            0
        );
        pair.frame(Frame::Consumed);
        assert_eq!(pair.event(), DONE);
        assert_eq!(pair.op(), Op::Stream(Frame::Fin));
        pair.upload(&upload[1024..]);
        pair.frame(Frame::Fin);
        pair.reset();
    });
}

#[test]
fn relay_watches_idle_upstream_during_credential_lookup() {
    for stale in [Message::Close(None), Message::text(r#"{"type":"error"}"#)] {
        with_pair(|pair| {
            let mut ws = pair.start();
            ws.send(Message::text(DONE)).expect("complete");
            assert_eq!(pair.event(), DONE);
            let held = pair.create();
            ws.send(stale).expect("stale");
            pair.reset();
            assert!(held.reply.is_closed());
            assert_eq!(pair.totals()["upstream_attempts"], 1);
            assert_eq!(pair.totals()["canceled"], 1);
        });
    }
}

#[test]
fn relay_keepalive_does_not_restart_credential_lookup() {
    with_pair(|pair| {
        let mut ws = pair.start();
        ws.send(Message::text(DONE)).expect("complete");
        assert_eq!(pair.event(), DONE);
        let held = pair.create();
        ws.send(Message::text(r#"{"type":"codex.rate_limits"}"#))
            .expect("limits");
        ws.send(Message::Ping(vec![1].into())).expect("ping");
        assert_eq!(ws.read().expect("pong"), Message::Pong(vec![1].into()));
        pair.release(held);
        assert!(ws.read().expect("second create").is_text());
        ws.send(Message::text(DONE)).expect("complete");
        assert_eq!(pair.event(), DONE);
        assert_eq!(pair.totals()["upstream_attempts"], 2);
        pair.generation.send_replace(blake3::hash(b"rotated"));
        assert_eq!(pair.op(), Op::Stream(Frame::Fin));
        pair.frame(Frame::Fin);
        pair.reset();
    });
}

#[test]
fn relay_frames_upgrade_failures_before_fin() {
    for (status, code) in [
        (429, "rate_limit_exceeded"),
        (422, "invalid_prompt"),
        (426, "upgrade_required"),
        (503, "server_error"),
    ] {
        with_pair(|pair| {
            let req = pair.create();
            pair.release(req);
            let mut socket = pair.connect();
            for line in BufReader::new(&socket).lines() {
                if line.expect("request").is_empty() {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 {status} Failure\r\nRetry-After: 7\r\nContent-Length: 0\r\n\r\n"
            )
            .expect("reject");
            let event: Value = serde_json::from_str(&pair.event()).expect("error");
            assert_eq!(event["status"], status);
            assert_eq!(event["error"]["code"], code);
            assert_eq!(event["error"]["resets_in_seconds"], 7);
            assert_eq!(pair.op(), Op::Stream(Frame::Fin));
            pair.frame(Frame::Fin);
            pair.reset();
        });
    }
}

#[test]
fn relay_preserves_raw_creates_and_rebuilds_identity_headers() {
    const PI_STYLE: &str = r#"{ "stream":true, "type":"response.create", "model":"gpt-5.6-sol",
      "instructions":"Use a local tool", "store":false, "prompt_cache_key":"independent",
      "input":[{"type":"message","role":"user","content":"hello"}],
      "client_metadata":{"originator":"pi","future_metadata":42},
      "tools":[{"type":"function","name":"lookup"}],
      "tool_choice":{"type":"function","name":"lookup"}, "future_option":{"arbitrary":1} }"#;
    // No store or cache key; the input and tool choice are for the backend to
    // interpret. Even an inference-invalid request must reach it as sent.
    const NATIVE_LITE: &str = r#"{"type":"response.create","model":"gpt-5.6-s\u006fl",
      "client_metadata":{"x-codex-routing-hint":"model=gpt-5.6-sol","ws_request_header_x_openai_internal_codex_responses_lite":"true"},
      "parallel_tool_calls":true,
      "input":[null,{"type":4},{"type":"additional_tools","role":"other","future":true,"tools":[{"type":"custom"}]}],
      "tools":[{"type":"function"}],"tool_choice":"required"}"#;
    let mut generated = Vec::new();
    for (headers, expected) in [
        (
            "Thread-Id: thread\r\nSession-Id: session\r\n",
            Some("thread"),
        ),
        ("Session-Id: session\r\n", Some("session")),
        ("Thread-Id: only\r\n", Some("only")),
        ("", None),
        ("", None),
    ] {
        let headers = format!(
            "{headers}Authorization: Bearer caller\r\nChatGPT-Account-Id: caller\r\nX-Arbitrary: caller\r\n"
        );
        with_raw_pair(
            &headers,
            vec![tau_proto::ModelName::new("gpt-5.6-sol")],
            |pair| {
                let req = pair.submit(PI_STYLE);
                pair.release(req);
                let socket = pair.connect();
                let mut ws = tungstenite::accept_hdr(
                    socket,
                    #[allow(clippy::result_large_err)]
                    |req: &WsRequest, response| {
                        let headers = req.headers();
                        let thread = headers["thread-id"].to_str().expect("thread id");
                        assert_eq!(headers["session-id"], thread);
                        if let Some(expected) = expected {
                            assert_eq!(thread, expected);
                        } else {
                            assert!(!thread.is_empty());
                            generated.push(thread.to_owned());
                        }
                        assert_eq!(headers["authorization"], "Bearer synthetic");
                        assert_eq!(headers["chatgpt-account-id"], "account");
                        assert!(!headers.contains_key("x-arbitrary"));
                        Ok(response)
                    },
                )
                .expect("upgrade");
                assert_eq!(ws.read().expect("raw request"), Message::text(PI_STYLE));
                ws.send(Message::text(DONE)).expect("completion");
                assert_eq!(pair.event(), DONE);

                let req = pair.submit(NATIVE_LITE);
                pair.release(req);
                assert_eq!(
                    ws.read().expect("second raw request"),
                    Message::text(NATIVE_LITE)
                );
                ws.send(Message::text(DONE)).expect("completion");
                assert_eq!(pair.event(), DONE);
                assert_eq!(pair.totals()["upstream_attempts"], 2);
            },
        );
    }
    assert_ne!(generated[0], generated[1]);
}

#[test]
fn relay_rejects_grant_violations_before_upstream() {
    for (model, extra, status) in [
        ("other", "", 400),
        ("gpt-5.6-sol", r#","type":"response.cancel""#, 400),
        ("gpt-5.6-sol", r#","model":"other""#, 400),
        ("gpt-5.6-sol", r#","service_tier":"priority""#, 400),
        (
            "gpt-5.6-sol",
            r#","client_metadata":{"x-codex-routing-hint":"model=other"}"#,
            400,
        ),
        (
            "gpt-5.6-sol",
            r#","client_metadata":{"x-codex-routing-hint":"model=gpt-5.6-sol;tier=priority"}"#,
            400,
        ),
        (
            "gpt-5.6-sol",
            r#","client_metadata":{},"client_metadata":{"x-codex-routing-hint":"model=other"}"#,
            400,
        ),
        (
            "gpt-5.6-sol",
            r#","client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}"#,
            400,
        ),
        ("gpt-5.6-sol", r#","tools":[{"type":"web_search"}]"#, 400),
        (
            "gpt-5.6-sol",
            r#","input":[0,{"type":"additional_tools","tools":[{"type":"web_search"}]}]"#,
            400,
        ),
        (
            "gpt-5.6-sol",
            r#","input":[{"type":"additional_tools","type":"message","tools":[{"type":"web_search"}]}]"#,
            400,
        ),
        (
            "gpt-5.6-sol",
            r#","input":[{"type":"message","type":"addition\u0061l_tools","tools":[{"type":"web_search"}]}]"#,
            400,
        ),
    ] {
        let create = format!(r#"{{"type":"response.create","model":"{model}"{extra}}}"#);
        with_raw_pair("", vec![], |pair| {
            pair.upload(&encode(&create));
            let error: Value = serde_json::from_str(&pair.event()).expect("error event");
            assert_eq!(error["status"], status, "{create}");
            assert!(matches!(
                pair.requests.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            assert!(pair.totals()["upstream_attempts"].as_u64().unwrap_or(0) == 0);
            assert_eq!(pair.op(), Op::Stream(Frame::Fin));
            pair.frame(Frame::Fin);
            pair.reset();
        });
    }
}

//! Offline Unix-socket HTTP/SSE tests through the built-in attempt path.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tau_proto::{ContextItem, PromptOperation, ProviderName};
use tau_provider::OutboundNetworkPolicy;

use super::summary_test_prompt;
use crate::chat_completions::ChatCompletionsProvider;
use crate::chat_completions::attempt::{PromptAttemptOutcome, run_prompt_attempt};
use crate::{BuiltinProviderProfile, ProviderCredential, parse_settings_profile};

const SOCKET_RESPONSE: &str = "Goal:\nverify socket transport";

/// Build the same credential-free profile accepted from Nix, even when the
/// socket file does not exist yet.
fn settings(socket: &Path, base_url: &str) -> Value {
    json!({
        "kind": "chat_completions",
        "base_url": base_url,
        "unix_socket": socket,
        "credential": {"kind": "none"},
        "application_idle_timeout_secs": 3,
        "models": [{"id": "local", "context_window": 8192}]
    })
}

fn parse_profile(settings: &Value) -> ChatCompletionsProvider {
    let (profile, credential) = parse_settings_profile(
        &ProviderName::new("local"),
        &serde_json::to_vec(settings).expect("serialize settings"),
    )
    .expect("valid profile");
    assert_eq!(credential, ProviderCredential::Keyless);
    let BuiltinProviderProfile::ChatCompletions(profile) = profile else {
        panic!("not a Chat Completions profile");
    };
    profile
}

fn run_attempt(
    profile: &ChatCompletionsProvider,
    network: &OutboundNetworkPolicy,
    operation: PromptOperation,
) -> PromptAttemptOutcome {
    let model = &profile.models[0];
    let mut prompt = summary_test_prompt(model);
    prompt.operation = operation;
    if operation.is_inference() {
        prompt.context.blocks.pop().expect("compaction trigger");
    }
    let mut writer = tau_proto::PeerOutputWriter::new(Vec::new());
    run_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
        None,
        profile,
        model,
        false,
        &mut writer,
        &mut || false,
        network,
        tau_proto::ProviderAttempt::ONE,
    )
}

/// Accept and respond to one full HTTP request, with bounded waits if a
/// regression sends somewhere else or sends an incomplete request.
fn serve_one(listener: UnixListener, status: &str, headers: &str, body: &str) -> Value {
    listener.set_nonblocking(true).expect("nonblocking accept");
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept Unix request: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("bound request reads");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("bound response writes");
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read request line");
    assert_eq!(line, "POST /prefix/v1/chat/completions HTTP/1.1\r\n");
    let mut host = None;
    let mut len = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).expect("read header"), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').expect("header");
        match name.to_ascii_lowercase().as_str() {
            "host" => host = Some(value.trim().to_owned()),
            "content-length" => len = Some(value.trim().parse().expect("length")),
            "authorization" | "proxy-authorization" => panic!("keyless request sent credentials"),
            _ => {}
        }
    }
    assert_eq!(host.as_deref(), Some("socket-only.invalid"));
    let mut request = vec![0; len.expect("Content-Length")];
    reader.read_exact(&mut request).expect("read request body");
    write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("send HTTP response");
    serde_json::from_slice(&request).expect("decode request")
}

/// Both finite operations use the same prefix, HTTP authority and socket-only
/// client even if startup network policy could not be prepared.
#[test]
fn unix_socket_streams_inference_and_local_summary() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let socket = directory.path().join("llama.sock");
    let profile = parse_profile(&settings(&socket, "http://socket-only.invalid/prefix/v1/"));
    let network = OutboundNetworkPolicy::from_environment(
        BTreeMap::from([("http_proxy".into(), "socks5://invalid.invalid:1234".into())]),
        None,
    );
    assert!(network.route_kind(&profile.base_url).is_err());
    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    for operation in [
        PromptOperation::Inference,
        PromptOperation::StandaloneCompaction,
    ] {
        let listener = listener.try_clone().expect("clone fixture listener");
        let server = thread::spawn(move || {
            let chunk = json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": SOCKET_RESPONSE},
                    "finish_reason": "stop"
                }]
            });
            serve_one(
                listener,
                "200 OK",
                "Content-Type: text/event-stream\r\n",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        });
        let outcome = run_attempt(&profile, &network, operation);
        let request = server.join().expect("Unix fixture completed");
        assert_eq!(request["model"], "local");
        assert_eq!(request["stream"], true);
        assert_eq!(request["messages"][0]["content"], "history");
        let PromptAttemptOutcome::Finished(finished) = outcome else {
            panic!("Unix request must finish");
        };
        if operation.is_inference() {
            assert_eq!(request["messages"].as_array().expect("messages").len(), 1);
            let [ContextItem::Message(message)] = finished.output_items.as_slice() else {
                panic!("expected one assistant message");
            };
            assert_eq!(
                message.content,
                [tau_proto::ContentPart::Text {
                    text: SOCKET_RESPONSE.to_owned()
                }]
            );
        } else {
            assert_eq!(request["messages"].as_array().expect("messages").len(), 2);
            assert_eq!(
                finished.output_items,
                [ContextItem::LocalCompactionNarrative(
                    tau_proto::LocalCompactionNarrativeItem {
                        narrative: SOCKET_RESPONSE.to_owned(),
                    }
                )]
            );
        }
    }
}

/// An absent socket never sends a request to the URL authority or configured
/// proxy. TCP listeners are local test canaries, not provider services.
#[test]
fn unix_socket_missing_does_not_contact_tcp_or_proxy() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let socket = directory.path().join("absent.sock");
    let origin = TcpListener::bind("127.0.0.1:0").expect("origin canary");
    let proxy = TcpListener::bind("127.0.0.1:0").expect("proxy canary");
    let profile = parse_profile(&settings(
        &socket,
        &format!("http://{}/v1", origin.local_addr().expect("origin address")),
    ));
    for environment in [
        BTreeMap::new(),
        BTreeMap::from([(
            "http_proxy".to_owned(),
            format!("http://{}", proxy.local_addr().expect("proxy address")),
        )]),
    ] {
        let outcome = run_attempt(
            &profile,
            &OutboundNetworkPolicy::from_environment(environment, None),
            PromptOperation::Inference,
        );
        let PromptAttemptOutcome::Retry { decision, .. } = outcome else {
            panic!("missing Unix socket must surface as an attempt failure");
        };
        assert_eq!(
            decision.class,
            tau_provider::retry_policy::RetryClass::Transport
        );
    }
    for listener in [origin, proxy] {
        listener.set_nonblocking(true).expect("nonblocking canary");
        assert_eq!(
            listener
                .accept()
                .expect_err("must not connect over TCP")
                .kind(),
            ErrorKind::WouldBlock
        );
    }
}

/// A server redirect cannot trigger a second request over the socket.
#[test]
fn unix_socket_does_not_follow_redirects() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let socket = directory.path().join("llama.sock");
    let profile = parse_profile(&settings(&socket, "http://socket-only.invalid/prefix/v1"));
    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    let server_listener = listener.try_clone().expect("clone fixture listener");
    let server = thread::spawn(move || {
        serve_one(
            server_listener,
            "307 Temporary Redirect",
            "Location: http://socket-only.invalid/forbidden\r\n",
            "",
        )
    });
    let outcome = run_attempt(
        &profile,
        &OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
        PromptOperation::Inference,
    );
    server.join().expect("Unix fixture completed");
    assert!(!matches!(outcome, PromptAttemptOutcome::Finished(_)));
    assert_eq!(
        listener
            .accept()
            .expect_err("must not follow redirect")
            .kind(),
        ErrorKind::WouldBlock
    );
}

/// The profile loader permits only explicit filesystem paths and plain HTTP
/// metadata while leaving ordinary TCP profiles unchanged.
#[test]
fn unix_socket_profile_validation_is_opt_in() {
    for (socket, url) in [
        ("", "http://localhost/v1"),
        ("relative.sock", "http://localhost/v1"),
        ("/run/foo\0.sock", "http://localhost/v1"),
        ("/run/llama.sock", ""),
        ("/run/llama.sock", "https://localhost/v1"),
        ("/run/llama.sock", "http:localhost/v1"),
        ("/run/llama.sock", "http://user:pass@localhost/v1"),
        ("/run/llama.sock", "http://@localhost/v1"),
        ("/run/llama.sock", "http://:@localhost/v1"),
        ("/run/llama.sock", "http://localhost/v1?query"),
        ("/run/llama.sock", "http://localhost/v1#fragment"),
    ] {
        let profile = settings(Path::new(socket), url);
        assert!(
            parse_settings_profile(
                &ProviderName::new("local"),
                &serde_json::to_vec(&profile).expect("serialize settings"),
            )
            .is_err()
        );
    }
    let mut profile = settings(Path::new("/run/llama.sock"), "https://localhost/v1");
    profile
        .as_object_mut()
        .expect("object")
        .remove("unix_socket");
    assert!(parse_profile(&profile).unix_socket.is_none());
}

//! Offline Unix-socket HTTP/SSE tests through the built-in attempt path.

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tau_proto::{
    ContextItem, EffectiveReasoningEffort, NativeReasoningEffort, PromptOperation, ProviderName,
    ReasoningIntensity, ReasoningIntent, ReasoningSelection,
};
use tau_provider::OutboundNetworkPolicy;

use super::summary_test_prompt;
use crate::chat_completions::attempt::{
    PromptAttemptOutcome, models_for_provider, run_prompt_attempt,
};
use crate::chat_completions::{ChatCompletionsCompat, ChatCompletionsProvider};
use crate::{BuiltinProviderProfile, ProviderCredential, parse_settings_profile};

const SOCKET_RESPONSE: &str = "Goal:\nverify socket transport";

/// Keep fixtures private while allowing for a long Nix TMPDIR.
fn fixture_socket() -> (tempfile::TempDir, PathBuf) {
    // Leave room for the terminating NUL on Unix systems with 104-byte
    // sun_path.
    const MAX_SOCKET_PATH_BYTES: usize = 103;
    let configured = tempfile::env::temp_dir();
    let parents = [
        configured.as_path(),
        Path::new("/tmp"),
        Path::new("/dev/shm"),
        configured.parent().unwrap_or(configured.as_path()),
    ];
    for parent in parents {
        let Ok(directory) = tempfile::Builder::new()
            .prefix("t")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)
        else {
            continue;
        };
        let socket = directory.path().join("s");
        if socket.is_absolute()
            && socket.as_os_str().as_encoded_bytes().len() <= MAX_SOCKET_PATH_BYTES
        {
            return (directory, socket);
        }
    }
    panic!(
        "no writable fixture directory yields a Unix socket path within {MAX_SOCKET_PATH_BYTES} bytes"
    );
}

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
    let (profile, credential) =
        parse_settings_profile(&serde_json::to_vec(settings).expect("serialize settings"))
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
    run_attempt_with_intensity(profile, network, operation, ReasoningIntensity::MEDIUM)
}

fn run_attempt_with_intensity(
    profile: &ChatCompletionsProvider,
    network: &OutboundNetworkPolicy,
    operation: PromptOperation,
    intensity: ReasoningIntensity,
) -> PromptAttemptOutcome {
    run_attempt_with_tools(profile, network, operation, intensity, Vec::new())
}

fn run_attempt_with_tools(
    profile: &ChatCompletionsProvider,
    network: &OutboundNetworkPolicy,
    operation: PromptOperation,
    intensity: ReasoningIntensity,
    tools: Vec<tau_proto::ToolDefinition>,
) -> PromptAttemptOutcome {
    let model = &profile.models[0];
    let mut prompt = summary_test_prompt(model);
    prompt.operation = operation;
    if !tools.is_empty() {
        prompt.tools = tools;
        prompt.tool_choice = tau_proto::ToolChoice::Auto;
    }
    let capability = &models_for_provider(&ProviderName::new("local"), profile)[0].efforts;
    let requested = ReasoningIntent::Intensity(intensity);
    prompt.model_params.effort = ReasoningSelection {
        requested,
        effective: capability.select(requested),
    };
    if operation.is_inference() {
        prompt.context.blocks.pop().expect("compaction trigger");
    }
    let mut writer = tau_proto::PeerOutputWriter::new(Vec::new());
    run_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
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

/// The default intensity must publish and send literal `high` on Qwen4, even
/// when the provider's shared OpenAI defaults would send `medium`.
#[test]
fn qwen4_family_selects_supported_efforts_and_honors_route_overrides() {
    use NativeReasoningEffort::{High, Low, Medium, XHigh};

    let (_directory, socket) = fixture_socket();
    let mut config = settings(&socket, "http://socket-only.invalid/prefix/v1/");
    config["compat"] = json!({
        "stream_options": true,
        "cache_usage": "open_ai",
        "reasoning_effort": {
            "mapping": [
                {"from": "0.0", "level": "minimal"},
                {"from": "0.2", "level": "low"},
                {"from": "0.35", "level": "medium"},
                {"from": "0.65", "level": "high"}
            ],
            "wire": "open_ai"
        }
    });
    config["models"] = json!([
        {"id": "qwen4:35b-a3b"},
        {"id": "qwen4:35b-a3b-mtp"},
        {"id": "qwen4:35b-a3b2"},
        {"id": "other/qwen4:35b-a3b"},
        {"id": "qwen4:35b-a3b-untuned", "compat": {}}
    ]);
    let mut profile = parse_profile(&config);
    let provider_name = ProviderName::new("local");
    let published = models_for_provider(&provider_name, &profile);
    for model in &published[..2] {
        for (millionths, level) in [
            (0, Low),
            (349_999, Low),
            (350_000, High),
            (500_000, High),
            (800_000, High),
            (800_001, XHigh),
            (1_000_000, XHigh),
        ] {
            assert_eq!(
                model.efforts.select(ReasoningIntent::Intensity(
                    ReasoningIntensity::from_millionths(millionths)
                )),
                EffectiveReasoningEffort::Native(level),
                "{} at {millionths}",
                model.id
            );
        }
    }
    for model in &published[2..4] {
        assert_eq!(
            model
                .efforts
                .select(ReasoningIntent::Intensity(ReasoningIntensity::MEDIUM)),
            EffectiveReasoningEffort::Native(Medium)
        );
    }
    assert_eq!(published[4].efforts, Default::default());

    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    profile.models = vec![profile.models.remove(1)];
    for (millionths, wire) in [(500_000, "high"), (900_000, "xhigh")] {
        let listener = listener.try_clone().expect("clone fixture listener");
        let server = thread::spawn(move || {
            let chunk = json!({"choices": [{
                "index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"
            }]});
            serve_one(
                listener,
                "200 OK",
                "Content-Type: text/event-stream\r\n",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        });
        let outcome = run_attempt_with_intensity(
            &profile,
            &crate::test_network_policy(),
            PromptOperation::Inference,
            ReasoningIntensity::from_millionths(millionths),
        );
        let request = server.join().expect("Unix fixture completed");
        assert!(matches!(outcome, PromptAttemptOutcome::Finished(_)));
        assert_eq!(request["model"], "qwen4:35b-a3b-mtp");
        assert_eq!(request["reasoning_effort"], wire);
        assert_eq!(request["stream_options"], json!({"include_usage": true}));
    }

    config.as_object_mut().expect("profile").remove("compat");
    let mut unconfigured = parse_profile(&config);
    assert_eq!(
        models_for_provider(&provider_name, &unconfigured)[0].efforts,
        published[0].efforts
    );
    unconfigured.compat = ChatCompletionsCompat::openai_defaults();
    assert_eq!(
        models_for_provider(&provider_name, &unconfigured)[0].efforts,
        published[0].efforts
    );

    config["compat"]["reasoning_effort"] = json!({
        "mapping": [{"from": "0.0", "level": "low"}],
        "wire": "omit"
    });
    let fixed = parse_profile(&config);
    assert_eq!(
        models_for_provider(&provider_name, &fixed)[0]
            .efforts
            .control,
        tau_proto::ReasoningEffortControl::Fixed { level: Low }
    );
}

/// A direct Renference profile uses the native Muse levels and inherits the
/// other wire controls without opting neighboring model IDs into those levels.
#[test]
fn glimmer_local_profile_publishes_and_sends_native_efforts() {
    use NativeReasoningEffort::{High, Low, Medium, XHigh};

    let (_directory, socket) = fixture_socket();
    let mut config = settings(&socket, "http://socket-only.invalid/prefix/v1");
    config["compat"] = json!({
        "stream_options": true,
        "parallel_tool_calls": true,
        "cache_usage": "open_ai"
    });
    let glimmer = json!({
        "id": "muse-glimmer-1.5",
        "context_window": 262144,
        "extra_body": {"temperature": 0.7, "top_p": 0.9, "top_k": 40}
    });
    config["models"] = json!([glimmer]);
    let profile = parse_profile(&config);
    let provider_name = ProviderName::new("local");
    let model = &models_for_provider(&provider_name, &profile)[0];
    assert_eq!(model.context_window, tau_proto::TokenCount::new(262_144));
    assert!(model.supports_parallel_tool_calls);

    for (millionths, level) in [(200_000, Low), (500_000, High), (900_000, XHigh)] {
        let intensity = ReasoningIntensity::from_millionths(millionths);
        assert_eq!(
            model.efforts.select(ReasoningIntent::Intensity(intensity)),
            EffectiveReasoningEffort::Native(level),
        );
    }

    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    let server = thread::spawn(move || {
        let chunk = json!({"choices": [{
            "index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"
        }]});
        serve_one(
            listener,
            "200 OK",
            "Content-Type: text/event-stream\r\n",
            &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
    });
    let outcome = run_attempt_with_tools(
        &profile,
        &crate::test_network_policy(),
        PromptOperation::Inference,
        ReasoningIntensity::from_millionths(200_000),
        vec![tau_proto::ToolDefinition {
            name: tau_proto::ToolName::new("lookup"),
            model_visible_name: None,
            description: None,
            parameters: Some(json!({"type": "object"})),
            format: None,
            tool_type: tau_proto::ToolType::Function,
        }],
    );
    let request = server.join().expect("Unix fixture completed");
    assert!(matches!(outcome, PromptAttemptOutcome::Finished(_)));
    assert_eq!(request["model"], "muse-glimmer-1.5");
    assert_eq!(request["reasoning_effort"], "low");
    assert_eq!(request["stream_options"], json!({"include_usage": true}));
    assert_eq!(request["tools"][0]["function"]["name"], "lookup");
    assert_eq!(request["parallel_tool_calls"], true);
    assert_eq!(request["temperature"], 0.7);
    assert_eq!(request["top_p"], 0.9);
    assert_eq!(request["top_k"], 40);
    for key in [
        "chat_template_kwargs",
        "presence_penalty",
        "tool_argument_grammars",
        "response_format",
    ] {
        assert!(request.get(key).is_none(), "unexpected {key}");
    }

    config["models"] = json!([
        glimmer,
        {"id": "muse-glimmer-1.0"},
        {"id": "muse-glimmer-1.5-other"},
        {"id": "meta-models/Muse-Glimmer-1.5-30B"}
    ]);
    config["compat"] = json!(ChatCompletionsCompat::openai_defaults());
    let published = models_for_provider(&provider_name, &parse_profile(&config));
    assert_eq!(published[0].efforts, model.efforts);
    let medium = ReasoningIntent::Intensity(ReasoningIntensity::MEDIUM);
    for neighbor in &published[1..] {
        assert_eq!(
            neighbor.efforts.select(medium),
            EffectiveReasoningEffort::Native(Medium)
        );
    }
    config["compat"]["reasoning_effort"] = json!({
        "mapping": [{"from": "0.0", "level": "none"}],
        "wire": "literal"
    });
    let custom = models_for_provider(&provider_name, &parse_profile(&config));
    assert_eq!(
        custom[0].efforts.select(medium),
        EffectiveReasoningEffort::Native(NativeReasoningEffort::None)
    );
    config["models"][0]["compat"] = json!({});
    let overridden = models_for_provider(&provider_name, &parse_profile(&config));
    assert_eq!(overridden[0].efforts, Default::default());
}

/// Profile, model and selected tier shape only the intended inference request.
#[test]
fn unix_socket_resolves_chat_generation_policy() {
    let (_directory, socket) = fixture_socket();
    let mut config = settings(&socket, "http://socket-only.invalid/prefix/v1");
    config["max_output_tokens"] = json!(30_000);
    config["extra_body"] = json!({"temperature": 0, "top_k": 20});
    config["compat"] = json!({"max_completion_tokens": true});
    config["models"] = json!([{
        "id": "qwen4:35b-a3b",
        "context_window": 65_536,
        "max_output_tokens": 25_000,
        "extra_body": {"temperature": 0.6, "top_p": 0.95, "presence_penalty": 1.2},
        "effort_overrides": {
            "low": {"max_output_tokens": 8192, "extra_body": {"temperature": 0.4}},
            "high": {"max_output_tokens": 16_384},
            "xhigh": {"max_output_tokens": 32_768}
        }
    }]);
    let profile = parse_profile(&config);
    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    for (operation, millionths, provider_cap, cap, temperature) in [
        (PromptOperation::Inference, Some(0), 30_000, Some(8192), 0.4),
        (
            PromptOperation::Inference,
            Some(500_000),
            30_000,
            Some(16_384),
            0.6,
        ),
        (
            PromptOperation::Inference,
            Some(900_000),
            30_000,
            Some(25_000),
            0.6,
        ),
        (
            PromptOperation::Inference,
            Some(900_000),
            20_000,
            Some(20_000),
            0.6,
        ),
        (PromptOperation::Inference, Some(500_000), 0, None, 0.6),
        (PromptOperation::Inference, None, 30_000, Some(25_000), 0.6),
        (
            PromptOperation::StandaloneCompaction,
            Some(0),
            30_000,
            Some(25_000),
            0.0,
        ),
    ] {
        let mut profile = profile.clone();
        profile.max_output_tokens = provider_cap;
        if millionths.is_none() {
            profile.models[0].compat = Some(profile.compat.clone());
        }
        let listener = listener.try_clone().expect("clone fixture listener");
        let server = thread::spawn(move || {
            let chunk = json!({"choices": [{
                "index": 0, "delta": {"content": SOCKET_RESPONSE}, "finish_reason": "stop"
            }]});
            serve_one(
                listener,
                "200 OK",
                "Content-Type: text/event-stream\r\n",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        });
        let outcome = run_attempt_with_intensity(
            &profile,
            &crate::test_network_policy(),
            operation,
            ReasoningIntensity::from_millionths(millionths.unwrap_or(0)),
        );
        assert!(matches!(outcome, PromptAttemptOutcome::Finished(_)));
        let request = server.join().expect("Unix fixture completed");
        assert_eq!(
            request.get("max_completion_tokens").and_then(Value::as_u64),
            cap
        );
        assert!(request.get("max_tokens").is_none());
        assert_eq!(request["temperature"].as_f64(), Some(temperature));
        assert_eq!(request["top_k"], 20);
        if operation.is_inference() {
            let selector = millionths.map(|effort| match effort {
                0 => "low",
                500_000 => "high",
                _ => "xhigh",
            });
            assert_eq!(
                request.get("reasoning_effort").and_then(Value::as_str),
                selector
            );
            assert_eq!(request["top_p"], 0.95);
            assert_eq!(request["presence_penalty"], 1.2);
        } else {
            assert!(request.get("top_p").is_none());
            assert!(request.get("presence_penalty").is_none());
        }
    }
}

/// Only a wire length stop with reasoning and no visible output may continue.
#[test]
fn unix_socket_length_retains_partial_output_for_continuation_policy() {
    let (_directory, socket) = fixture_socket();
    let profile = parse_profile(&settings(&socket, "http://socket-only.invalid/prefix/v1"));
    let listener = UnixListener::bind(&socket).expect("bind fixture socket");
    for (mut delta, reasoning_only, unfinished_tool) in [
        (json!({"content": "", "tool_calls": []}), true, false),
        (json!({"content": "partial answer"}), false, false),
        (
            json!({"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "function": {"name": "check", "arguments": "{"}
            }]}),
            false,
            false,
        ),
        (
            json!({"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "function": {"arguments": "{"}
            }]}),
            true,
            true,
        ),
    ] {
        delta["reasoning_content"] = json!("retained reasoning");
        let listener = listener.try_clone().expect("clone fixture listener");
        let server = thread::spawn(move || {
            let chunk = json!({
                "choices": [{"index": 0, "delta": delta, "finish_reason": "length"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 42}
            });
            serve_one(
                listener,
                "200 OK",
                "Content-Type: text/event-stream\r\n",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        });
        let outcome = run_attempt(
            &profile,
            &crate::test_network_policy(),
            PromptOperation::Inference,
        );
        server.join().expect("Unix fixture completed");
        let PromptAttemptOutcome::Finished(finished) = outcome else {
            panic!("wire length must surface as a response terminal");
        };
        let finished = finished.into_canonical(tau_proto::FinalStatusDisposition::Accepted);
        assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Length);
        assert_eq!(
            finished.has_replay_safe_reasoning_only_output(),
            reasoning_only
        );
        if unfinished_tool {
            assert!(
                finished
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("incomplete call"))
            );
        } else {
            assert_eq!(finished.error, None);
        }
        assert_eq!(
            finished
                .usage
                .expect("reported usage")
                .response_received_tokens,
            42
        );
    }
}

/// Both finite operations use the same prefix, HTTP authority and socket-only
/// client even if startup network policy could not be prepared.
#[test]
fn unix_socket_streams_inference_and_local_summary() {
    let (_directory, socket) = fixture_socket();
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
    let (_directory, socket) = fixture_socket();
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
    let (_directory, socket) = fixture_socket();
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
            parse_settings_profile(&serde_json::to_vec(&profile).expect("serialize settings"))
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

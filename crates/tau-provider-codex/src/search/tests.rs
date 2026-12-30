//! Mock the standalone product endpoint, never a live subscription.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use super::*;

fn call(args: Value) -> ToolStarted {
    ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        call_id: "search".into(),
        tool_name: tau_proto::ToolName::new("search"),
        arguments: tau_proto::json_to_cbor(&args),
        agent_id: "agent".parse().expect("agent"),
        originator: Default::default(),
        invocation_policy: tau_proto::ToolInvocationPolicy {
            standalone_search: Some(Box::new(tau_proto::StandaloneSearch {
                model: "personal/gpt-6-sol".into(),
                access: ProviderWebSearchAccess::Cached,
                context_size: Some(tau_proto::WebSearchContextSize::High),
            })),
            ..Default::default()
        },
    }
}

#[test]
fn standalone_search_binds_account_settings_and_ref_chain_without_history() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fake server");
    let base = format!(
        "http://{}/backend-api",
        listener.local_addr().expect("address")
    );
    let server = std::thread::spawn(move || {
        let mut captured = Vec::new();
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().expect("connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).expect("headers"), 0);
            }
            let headers = headers.to_ascii_lowercase();
            assert!(headers.starts_with("post /backend-api/codex/alpha/search "));
            assert!(headers.contains("authorization: bearer fake-token"));
            assert!(headers.contains("chatgpt-account-id: fake-account"));
            let length = headers
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .expect("length")
                .parse()
                .expect("number");
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("request");
            captured.push(serde_json::from_slice::<Value>(&body).expect("json"));
            let reply = r#"{"output":"page turn0search0","encrypted_output":"private","results":[{"ref_id":"turn0search0"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .expect("reply");
        }
        captured
    });
    let network = tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None);
    let session = "private-session".parse().expect("session");
    for args in [
        json!({"query":"π & a=b"}),
        json!({"open":"https://example.org/a?b=1","lineno":42}),
        json!({"open":"turn0search0","find":"x"}),
        json!({"open":"turn0search0","click":5}),
    ] {
        let mut call = call(args.clone());
        if args.get("query").is_some() {
            call.invocation_policy.allowed_web_domains = Some(vec!["example.org".into()]);
        } else {
            call.invocation_policy
                .standalone_search
                .as_mut()
                .expect("binding")
                .access = ProviderWebSearchAccess::Live;
        }
        let output = Request::prepare(&session, &call)
            .expect("prepare")
            .execute_at(
                ResolvedCredentials::new("fake-token".into(), Some("fake-account".into())),
                &network,
                &GenerationCancellation::default(),
                &base,
            )
            .expect("response");
        assert_eq!(output, "page turn0search0");
    }
    let requests = server.join().expect("fake server");
    let id = requests[0]["id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .expect("thread id");
    for (session_name, agent) in [
        ("other-session", "agent"),
        ("private-session", "other-agent"),
    ] {
        let mut other = call(json!({"query":"π & a=b"}));
        other.invocation_policy.allowed_web_domains = Some(vec!["example.org".into()]);
        other.agent_id = agent.parse().expect("agent");
        let request =
            Request::prepare(&session_name.parse().expect("session"), &other).expect("prepare");
        let other_id = request.envelope["id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .expect("thread id");
        assert_ne!(other_id, id);
    }
    assert_ne!(id, "private-session");
    assert_eq!(
        requests[0],
        json!({"id":id,"model":"gpt-6-sol","commands":{"search_query":[{"q":"π & a=b"}]},"settings":{"external_web_access":false,"filters":{"allowed_domains":["example.org"]},"search_context_size":"high"},"max_output_tokens":8192})
    );
    for request in &requests[1..] {
        assert_eq!(request["id"], id);
        assert_eq!(request["settings"]["external_web_access"], true);
        assert!(request.get("input").is_none());
    }
    assert_eq!(
        requests[1]["commands"],
        json!({"open":[{"ref_id":"https://example.org/a?b=1","lineno":42}]})
    );
    assert_eq!(
        requests[2]["commands"],
        json!({"find":[{"ref_id":"turn0search0","pattern":"x"}]})
    );
    assert_eq!(
        requests[3]["commands"],
        json!({"click":[{"ref_id":"turn0search0","id":5}]})
    );
}

#[test]
fn standalone_search_denies_navigation_overrides_and_pre_cancelled_requests() {
    let session = "session".parse().expect("session");
    for args in [
        json!({"open":"https://elsewhere.invalid/"}),
        json!({"open":"turn0search0","click":1}),
        json!({"query":"ok","input":"history"}),
        json!({"query":"ok","settings":{}}),
    ] {
        let mut call = call(args);
        call.invocation_policy.allowed_web_domains = Some(vec!["example.org".into()]);
        assert!(Request::prepare(&session, &call).is_err());
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("fake server");
    listener.set_nonblocking(true).expect("nonblocking");
    let cancel = GenerationCancellation::default();
    cancel.cancel();
    let response = Request::prepare(&session, &call(json!({"query":"test"})))
        .expect("request")
        .execute_at(
            ResolvedCredentials::new("fake-token".into(), None),
            &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
            &cancel,
            &format!("http://{}", listener.local_addr().expect("address")),
        );
    assert_eq!(response, Err("native search cancelled"));
    assert!(listener.accept().is_err());
}

#[test]
fn standalone_search_checks_each_text_field_at_the_utf8_byte_boundary() {
    let session = "session".parse().expect("session");
    let boundary = "é".repeat(2048);
    assert_eq!(boundary.len(), 4096);
    for field in ["query", "open", "find"] {
        let prepare = |text: &str| {
            let mut args = if field == "find" {
                json!({"open":"turn0search0"})
            } else {
                json!({})
            };
            args[field] = json!(text);
            Request::prepare(&session, &call(args))
        };
        assert!(prepare(&boundary).is_ok(), "{field}");
        assert_eq!(
            prepare(&format!("{boundary}x")).err().as_deref(),
            Some(format!("{field} must be at most 4096 UTF-8 bytes").as_str())
        );
        for blank in ["", " \t\n\u{2003}"] {
            assert_eq!(
                prepare(blank).err().as_deref(),
                Some(format!("{field} must not be empty or whitespace-only").as_str())
            );
        }
    }
}

//! Compare the actual full Codex frame after restart to the items emitted
//! before it.

use std::net::TcpListener;

use rustix::event::{PollFd, PollFlags, poll};
use serde_json::{Value, json};
use tau_provider_codex::{
    AttemptOutcome, CodexMode, CodexRuntime, NeverAbort, Prompt, ResolvedCredentials,
    resolved_config_for_provider_model,
};

use super::super::dispatch::provider_text_response;
use super::*;

/// Run a fresh production WebSocket client and capture its sole request frame.
fn exchange(
    listener: &TcpListener,
    source: &AgentPromptCreated,
    emitted: &[Value],
) -> (Value, Vec<ContextItem>) {
    let base = format!(
        "http://{}/backend-api",
        listener.local_addr().expect("address")
    );
    let config = resolved_config_for_provider_model(
        &source.model.provider,
        &source.model.model,
        ResolvedCredentials::new("fixture".into(), None),
        CodexMode::Standard,
    )
    .with_test_base_url(base);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None);
    let runtime = CodexRuntime::new(Arc::new(network));
    let prompt = Prompt {
        system_prompt: &source.system_prompt,
        context: &source.context,
        tools: &source.tools,
        hosted_tools: &source.hosted_tools,
        params: source.model_params,
        tool_choice: source.tool_choice,
        compaction: source.compaction,
        originator: &source.originator,
        session_id: &source.session_id,
        agent_id: &source.agent_id,
        debug_provider_requests: false,
    };
    std::thread::scope(|scope| {
        let server = scope.spawn(move || {
            let mut fds = [PollFd::new(listener, PollFlags::IN)];
            assert_eq!(poll(&mut fds, 10_000).expect("poll connection"), 1, "accept timeout");
            let (socket, _) = listener.accept().expect("connection");
            socket.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
            let mut ws = tungstenite::accept(socket).expect("upgrade");
            let frame = ws.read().expect("response.create");
            for (index, item) in emitted.iter().enumerate() {
                if item["type"] == "message" {
                    let added = json!({"type":"response.output_item.added", "output_index":index, "item":{"type":"message", "role":"assistant", "phase":"commentary", "content":[]}});
                    ws.send(added.to_string().into()).expect("provisional message");
                }
                let event = json!({"type":"response.output_item.done","output_index":index,"item":item});
                ws.send(event.to_string().into()).expect("output item");
            }
            ws.send(json!({"type":"response.completed","response":{"id":"resp_fixture"}}).to_string().into()).expect("terminal");
            serde_json::from_str(frame.to_text().expect("text")).expect("request JSON")
        });
        let AttemptOutcome::Finished(result) = runtime.run_attempt(
            source.agent_prompt_id.as_str(),
            &config,
            &prompt,
            &mut NeverAbort,
            &mut |_| {},
        ) else {
            panic!("expected completed inference")
        };
        assert!(!result.state.requests_continuation());
        (
            server.join().expect("server"),
            result.state.into_output_items(),
        )
    })
}

#[test]
fn codex_full_wire_replays_ordered_output_items_after_journal_restart() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let emitted = vec![
        json!({"type":"message","role":"assistant","phase":"future_phase","foobar":"bazinga","content":[{"type":"output_text","text":"Observed.","foobar":"bazinga"},{"type":"future_part","foobar":"bazinga"}]}),
        json!({"type":"foobar","foobar":"bazinga"}),
        json!({"type":"message","role":"assistant","content":[{"type":"future_part","foobar":"bazinga"}]}),
        json!({"type":"message","role":"assistant","internal_chat_message_metadata_passthrough":{"content_token_count":31,"cell_id":"unattested","executed_tool_calls":[],"tool_calls_complete":true,"foobar":"bazinga"},"content":[{"type":"output_text","text":"Done.","content_token_count":5}]}),
    ];
    let mut h = quiet_provider_harness(&state).expect("harness");
    let agent = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("first user turn".into()))
        .expect("first dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let (wire, items) = exchange(&listener, &first, &emitted);
    assert!(
        matches!(&items[..], [ContextItem::Message(msg), ContextItem::UnknownProviderItem(_), ContextItem::UnknownProviderItem(_), ContextItem::Message(_)] if msg.phase.is_none())
    );
    let mut response = provider_text_response(&first.agent_prompt_id, agent.clone(), "");
    response.output_items = items;
    h.handle_provider_response_finished(response)
        .expect("commit");
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&state, "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    resumed
        .dispatch_prompt_for_agent(
            &agent,
            PendingPrompt::user("distinct second user turn".into()),
        )
        .expect("second dispatch");
    let second = read_nth_prompt_created(&resumed, 0);
    let (full, _) = exchange(&listener, &second, &[]);
    assert_eq!(full["type"], "response.create");
    assert!(full.get("previous_response_id").is_none());
    let mut expected = wire["input"].as_array().expect("first input").clone();
    let mut replay = emitted;
    replay[3]["internal_chat_message_metadata_passthrough"] = json!({"foobar":"bazinga"});
    expected.extend(replay);
    let input = full["input"].as_array().expect("full input");
    assert_eq!(input.len(), expected.len() + 2);
    assert_eq!(input[..expected.len()], expected);
    let notice = &input[expected.len()];
    assert_eq!(notice["role"], "developer");
    assert!(
        notice["content"][0]["text"]
            .as_str()
            .expect("restart notice")
            .starts_with("<session_notice ")
    );
    assert_eq!(
        input.last(),
        Some(
            &json!({"role":"user","content":[{"type":"input_text","text":"distinct second user turn"}]})
        )
    );
    resumed.shutdown().expect("shutdown");
}

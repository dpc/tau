//! Compare the actual full Codex frame after restart to the items emitted
//! before it.

use std::net::TcpListener;

use rustix::event::{PollFd, PollFlags, poll};
use serde_json::{Value, json};
use tau_provider_codex::{
    AttemptOutcome, CodexMode, CodexRuntime, NeverAbort, Prompt, ResolvedCredentials,
    resolved_config_for_provider_model,
};

use super::super::dispatch::{RejectingStatusTool, provider_text_response};
use super::*;
use crate::harness::assistant_text_from_output_items;

/// Serve all scripted rounds on the same socket, recording outgoing request
/// frames.
fn serve(listener: &TcpListener, rounds: &[&[Value]]) -> Vec<Value> {
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, 10_000).expect("poll connection"),
        1,
        "accept timeout"
    );
    let (socket, _) = listener.accept().expect("connection");
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut ws = tungstenite::accept(socket).expect("upgrade");
    rounds.iter().map(|emitted| {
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
    }).collect()
}

fn run_prompt(
    runtime: &CodexRuntime,
    listener: &TcpListener,
    source: &AgentPromptCreated,
) -> Vec<ContextItem> {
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
    result.state.into_output_items()
}

fn runtime() -> CodexRuntime {
    let network = tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None);
    CodexRuntime::new(Arc::new(network))
}

/// Capture a full frame using a fresh client without a connection-local anchor.
fn exchange(
    listener: &TcpListener,
    source: &AgentPromptCreated,
    emitted: &[Value],
) -> (Value, Vec<ContextItem>) {
    std::thread::scope(|scope| {
        let server = scope.spawn(|| serve(listener, &[emitted]));
        let items = run_prompt(&runtime(), listener, source);
        (server.join().expect("server").remove(0), items)
    })
}

#[test]
fn codex_live_wire_chains_after_accepted_trailers() {
    // SPEC-provider-history-continuity: the socket's anchor is built from
    // received output, independently of what the harness later publishes.
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.install_internal_tool_handlers(vec![Arc::new(RejectingStatusTool)]);
    let agent = ensure_test_user_agent(&mut h);
    let role = h.role_name_for_agent_id(&agent);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("request_attention"));
    h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("first".into()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let description = "Final validation and follow-up checks are underway";
    let emitted = [
        json!({"type":"message","role":"assistant","phase":"final_answer","content":[
        {"type":"output_text","text":format!("Résumé.\r\ntau-status: waiting - {description}")},
        {"type":"output_text","text":format!("{}\u{1}\r\ntau-request-attention: Approve?\r\n", "\u{2063}".repeat(68))}]}),
    ];
    let frames = std::thread::scope(|scope| {
        let server = scope.spawn(|| serve(&listener, &[&emitted, &[]]));
        let runtime = runtime();
        let mut response = provider_text_response(&first.agent_prompt_id, agent.clone(), "");
        response.output_items = run_prompt(&runtime, &listener, &first);
        response.provider_response_id = Some("resp_fixture".into());
        h.handle_provider_response_finished(response)
            .expect("commit");
        let status = &h.agent_runtime.agent_registry.agents[&agent]
            .turn
            .work_status;
        assert_eq!(status.phase(), tau_proto::AgentWorkStatusPhase::Waiting);
        assert_eq!(status.title(), Some(description));
        let canonical = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(r)
                    if r.agent_prompt_id == first.agent_prompt_id =>
                {
                    Some(r)
                }
                _ => None,
            })
            .expect("terminal");
        assert_eq!(
            assistant_text_from_output_items(&canonical.output_items).as_deref(),
            Some("Résumé.")
        );
        // Cold journal admission must reject a cut inside a Unicode scalar
        // rather than panic or silently use a different model-visible prefix.
        let mut corrupt = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let terminal = corrupt
            .iter_mut()
            .find_map(|record| match &mut record.event {
                Event::ProviderResponseFinished(r)
                    if r.agent_prompt_id == first.agent_prompt_id =>
                {
                    Some(r)
                }
                _ => None,
            })
            .expect("persisted terminal");
        terminal.accepted_trailer_text[0].offset = 2; // inside 'é'
        let error = tau_core::AgentTree::try_from_events(agent.clone(), &corrupt)
            .expect_err("invalid journal cut");
        assert!(
            error
                .to_string()
                .contains("invalid accepted trailer text offsets")
        );
        h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("second".into()))
            .expect("continue");
        let second = read_nth_prompt_created(&h, 1);
        run_prompt(&runtime, &listener, &second);
        server.join().expect("server")
    });
    assert_eq!(frames[1]["previous_response_id"], "resp_fixture");
    assert_eq!(
        frames[1]["input"],
        json!([{"role":"user","content":[{"type":"input_text","text":"second"}]}])
    );
    h.shutdown().expect("shutdown");
}

/// SPEC-provider-history-continuity: cold replay retains accepted trailer
/// text while enforcing the provider metadata trust boundary.
#[test]
fn codex_full_wire_replays_ordered_output_items_after_journal_restart() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let emitted = vec![
        json!({"type":"message","role":"assistant","phase":"future_phase","foobar":"bazinga","content":[{"type":"output_text","text":"Observed.","foobar":"bazinga"},{"type":"future_part","foobar":"bazinga"}]}),
        json!({"type":"foobar","foobar":"bazinga"}),
        json!({"type":"message","role":"assistant","content":[{"type":"future_part","foobar":"bazinga"}]}),
        json!({"type":"message","role":"assistant","internal_chat_message_metadata_passthrough":{"content_token_count":31,"cell_id":"unattested","executed_tool_calls":[],"tool_calls_complete":true,"foobar":"bazinga"},"content":[{"type":"output_text","text":"tau-status: done - Finished\u{2063}\u{2063}\u{1}","content_token_count":5}]}),
    ];
    let mut h = quiet_provider_harness(&state).expect("harness");
    h.install_internal_tool_handlers(vec![Arc::new(RejectingStatusTool)]);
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
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&agent]
            .turn
            .work_status
            .title(),
        Some("Finished")
    );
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

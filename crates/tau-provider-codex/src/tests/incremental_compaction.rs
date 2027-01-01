//! Runtime exercise of socket-local standalone compaction.
use serde_json::json;
use tau_proto::{AssistantResponseBlock, ContextBlock, ContextItem, UserInputBlock};

use super::*;

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Warm,
    Call,
    Native,
    Summary,
    Stale,
    Text,
}

/// Accept multiple turns per socket, continuing the script after a repair.
pub(super) fn serve(stream: path_std_net::TcpStream, counts: &TransportCounts, script: &[Reply]) {
    let mut socket = tungstenite::accept(stream).expect("upgrade");
    counts
        .ws_upgrade_requests
        .fetch_add(1, path_std_sync_atomic::Ordering::SeqCst);
    while let Ok(tungstenite::Message::Text(frame)) = socket.read() {
        let index = {
            let mut requests = counts.requests.lock().expect("frames");
            requests.push(serde_json::from_str(&frame).expect("request JSON"));
            requests.len() - 1
        };
        let item = match script[index] {
            Reply::Warm => {
                socket
                    .send(tungstenite::Message::Text(
                        json!({"type":"response.completed","response":{"id":"warm"}})
                            .to_string()
                            .into(),
                    ))
                    .expect("prewarm");
                continue;
            }
            Reply::Call => {
                json!({"type":"function_call","name":"status","call_id":"call-before-compaction","arguments":"{}"})
            }
            Reply::Native => json!({"type":"compaction","id":"cmp","encrypted_content":"opaque"}),
            Reply::Summary | Reply::Text => {
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"checkpoint"}]})
            }
            Reply::Stale => {
                socket.send(tungstenite::Message::Text(json!({"type":"error","error":{"code":"previous_response_not_found","message":"expired"}}).to_string().into())).expect("send error");
                return;
            }
        };
        for event in [
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":format!("resp_{index}")}}),
        ] {
            socket
                .send(tungstenite::Message::Text(event.to_string().into()))
                .expect("send response");
        }
        if index + 1 == script.len() {
            return;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Exact,
    StaleId,
    ChangedTools,
    MixedChain,
    Reordered,
    Prewarm,
}

#[test]
fn incremental_compaction_uses_exact_live_prefix_and_replays_replacement() {
    for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
        for local in [false, true] {
            for case in [
                Case::Exact,
                Case::StaleId,
                Case::ChangedTools,
                Case::MixedChain,
                Case::Reordered,
                Case::Prewarm,
            ] {
                exercise_chain(mode, local, case);
            }
        }
    }
}

fn exercise_chain(mode: CodexMode, local: bool, case: Case) {
    use Reply::{Call, Native, Stale, Summary, Text, Warm};
    let stale = case == Case::StaleId;
    let script: &'static [Reply] = match (local, case) {
        (true, Case::StaleId) => &[Call, Stale, Summary, Text],
        (false, Case::StaleId) => &[Call, Stale, Native, Text],
        (true, Case::MixedChain) => &[Call, Text, Summary, Text],
        (false, Case::MixedChain) => &[Call, Text, Native, Text],
        (true, Case::Prewarm) => &[Warm, Summary, Text],
        (false, Case::Prewarm) => &[Warm, Native, Text],
        (true, _) => &[Call, Summary, Text],
        (false, _) => &[Call, Native, Text],
    };
    let server = spawn_loopback_server(LoopbackResponseMode::Chain(script));
    let mut config = resolved_config_for_model(
        &ModelName::new(if local {
            "gpt-6.3-astra"
        } else {
            "gpt-5.6-sol"
        }),
        ResolvedCredentials::new("token".to_owned(), None),
        mode,
    )
    .with_native_compaction(!local);
    config.inner.base_url = server.base_url();
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session = tau_proto::SessionId::parse("chain-session").expect("session");
    let agent = tau_proto::AgentId::parse("chain-agent").expect("agent");
    let mut context = compact_mixed_prefix_context();
    let seed = tau_proto::PromptContext {
        blocks: context.blocks[..1].to_vec(),
    };
    let mut tools = [tau_proto::ToolDefinition {
        name: tau_proto::ToolName::new("status"),
        model_visible_name: None,
        description: None,
        tool_type: tau_proto::ToolType::Function,
        parameters: Some(json!({"type":"object"})),
        format: None,
    }];
    let mut ordinary = test_prompt_payload(&session, &agent, &seed);
    ordinary.system_prompt = "fixed";
    ordinary.tools = &tools;
    let respond = |request: &Prompt<'_>| {
        let AttemptOutcome::Finished(first) =
            runtime.run_attempt("seed", &config, request, &mut NeverAbort, &mut |_| {})
        else {
            panic!("seed")
        };
        ContextBlock::AssistantResponse(AssistantResponseBlock {
            provider_response_id: first.state.response_id.clone(),
            output_items: first.state.into_output_items(),
            backend: None,
            usage: None,
        })
    };
    if case == Case::Prewarm {
        assert!(matches!(
            runtime.prewarm(&config, session.as_str(), &ordinary, &mut NeverAbort),
            PrewarmOutcome::Installed
        ));
    } else {
        context.blocks[1] = respond(&ordinary);
    }
    if case == Case::Reordered {
        context.blocks.insert(1, seed.blocks[0].clone());
    }
    if matches!(case, Case::ChangedTools | Case::MixedChain) {
        tools[0].description = Some("changed".to_owned());
    }
    if case == Case::MixedChain {
        let trigger = context.blocks.pop().expect("trigger");
        let mut continuation = test_prompt_payload(&session, &agent, &context);
        continuation.system_prompt = "fixed";
        continuation.tools = &tools;
        let response = respond(&continuation);
        context.blocks.extend([response, trigger]);
    }
    let mut request = test_prompt_payload(&session, &agent, &context);
    request.system_prompt = "fixed";
    request.tools = &tools;
    let mut result = runtime.compact("compact", &config, &request, &mut NeverAbort);
    if local && stale {
        assert!(matches!(
            result,
            CompactOutcome::Retry {
                backend_reached: true,
                ..
            }
        ));
        result = runtime.compact_numbered(
            "compact",
            LogicalAttempt::new(2),
            &config,
            &request,
            &mut NeverAbort,
        );
    }
    let CompactOutcome::Finished {
        output_items,
        input_bytes,
        ..
    } = result
    else {
        panic!("compact")
    };
    assert_compaction_bytes_match_ordinary_inputs(&config, &request, &output_items, input_bytes);
    let replacement = match &output_items[0] {
        ContextItem::LocalCompactionNarrative(n) => n.replacement_item(),
        item => item.clone(),
    };
    let installed = tau_proto::PromptContext {
        blocks: vec![
            ContextBlock::UserInput(UserInputBlock {
                items: vec![replacement],
            }),
            seed.blocks[0].clone(),
        ],
    };
    let next = Prompt {
        context: &installed,
        ..request
    };
    assert!(matches!(
        runtime.run_attempt("next", &config, &next, &mut NeverAbort, &mut |_| {}),
        AttemptOutcome::Finished(_)
    ));
    let frames = server.counts.requests.lock().expect("frames");
    assert_eq!(frames.len(), script.len());
    if case == Case::MixedChain {
        assert_eq!(frames[1]["previous_response_id"], "resp_0");
    }
    let compact = &frames[1 + usize::from(case == Case::MixedChain)];
    if !matches!(case, Case::Exact | Case::StaleId) {
        assert!(compact.get("previous_response_id").is_none());
        assert!(compact["input"].as_array().expect("input").len() > 2);
        if matches!(case, Case::ChangedTools | Case::MixedChain) {
            assert!(compact.to_string().contains("changed"));
        }
    } else {
        assert_eq!(compact["previous_response_id"], "resp_0");
        assert_eq!(compact["input"].as_array().expect("input").len(), 2);
        assert_eq!(compact["input"][0]["type"], "function_call_output");
        assert_eq!(compact["tools"], frames[0]["tools"]);
        if local {
            assert_eq!(compact["tool_choice"], "none");
            assert!(compact["input"][1].to_string().contains("summary_request"));
        } else {
            assert_eq!(compact["tool_choice"], "auto");
            assert_eq!(compact["input"][1]["type"], "compaction_trigger");
        }
    }
    if stale {
        assert!(frames[2].get("previous_response_id").is_none());
        assert!(frames[2]["input"].as_array().expect("input").len() > 2);
    }
    assert_eq!(
        frames.last().expect("post-install frame"),
        &serde_json::to_value(responses::build_ws_envelope(
            config.wire(),
            &next,
            None,
            None
        ))
        .expect("serialize next request")
    );
}

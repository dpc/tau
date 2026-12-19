//! An accepted snippet keeps its route but not revoked role grants.

use super::*;

fn setup_assets(dir: &std::path::Path) -> Harness {
    let mut h = quiet_provider_harness(dir).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    register_asset_routes(&mut h);
    h
}

fn park_asset_request(h: &mut Harness, prompt: &AgentPromptCreated) {
    park_request(
        h,
        prompt,
        "render_asset",
        "tool=import_tool('functions','render_asset')\nawait tool()",
    );
}

fn park_request(h: &mut Harness, prompt: &AgentPromptCreated, visible: &str, code: &str) {
    batch(h, prompt, &[("outer", "main", code)]);
    callback(h);
    connect_test_tool(h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept request");
    callback(h);
    assert!(
        matches!(&h.runtime_io.publication.pending_intercept.as_ref().expect("held").event,Event::ToolRequest(r) if r.tool_name.as_str()==visible)
    );
}

fn release_request(h: &mut Harness) {
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit request");
}

#[test]
fn scoped_exec_keeps_dispatch_winner_across_model_switch() {
    for scoped_first in [true, false] {
        let td = TempDir::new().expect("directory");
        let mut h = setup_assets(td.path());
        let (initial, next, winner, fresh) = if scoped_first {
            ("test/model", "other/model", "scoped_asset", "generic_asset")
        } else {
            ("other/model", "test/model", "generic_asset", "scoped_asset")
        };
        if !scoped_first {
            select_asset_model(&mut h, initial);
        }
        let prompt = start_exec_prompt(&mut h, true);
        assert_eq!(prompt.model, tau_proto::ModelId::from(initial));
        let owner = h
            .tool_routing
            .registry
            .resolve_provider(winner)
            .expect("winner")
            .connection_id
            .clone();
        select_asset_model(&mut h, next);
        let live = h
            .resolve_enabled_tool_spec_for_agent(&ToolName::new("render_asset"), &prompt.agent_id)
            .expect("live selection");
        assert_eq!(live.name.as_str(), fresh);
        park_asset_request(&mut h, &prompt);
        release_request(&mut h);
        let calls = nested_calls(&h, "outer", winner);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            h.tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(&calls[0]),
            Some(&owner)
        );
        h.handle_extension_event_inner(
            &owner,
            Event::ToolResultReported(final_tool_result(calls[0].as_str(), winner, "rendered")),
        )
        .expect("complete child");
        drive(&mut h, 1);
        let continuation = read_nth_prompt_created(&h, 1);
        h.handle_provider_response_finished(provider_text_response(
            &continuation.agent_prompt_id,
            continuation.agent_id,
            "done",
        ))
        .expect("finish");
        h.dispatch_prompt_for_agent(&prompt.agent_id, PendingPrompt::user("render again".into()))
            .expect("fresh prompt");
        let new_prompt = read_nth_prompt_created(&h, 2);
        assert_eq!(new_prompt.model, tau_proto::ModelId::from(next));
        let selected = h
            .frozen_tool_spec_for_prompt(
                &ToolName::new("render_asset"),
                &new_prompt.agent_prompt_id,
            )
            .expect("fresh selection");
        assert_eq!(selected.name.as_str(), fresh);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn scoped_exec_keeps_policy_tags_after_route_move() {
    let td = TempDir::new().expect("directory");
    let mut h = setup_assets(td.path());
    h.config.tool_policy = serde_json::from_value(serde_json::json!({"rules":{
        "replacement":{"when":{"model_tags":["replacement"]},"disable_tool_tags":["scoped_asset"]}
    }}))
    .expect("policy");
    let prompt = start_exec_prompt(&mut h, true);
    let owner = h.provider_runtime.model_routes[&prompt.model].clone();
    let mut info = h.provider_runtime.model_info[&prompt.model].clone();
    info.tags.push(tau_proto::ModelTag::new("replacement"));
    connect_ready_configured_extension(
        &mut h,
        "zzz-provider",
        "zzz-provider",
        tau_proto::ClientKind::Provider,
    );
    h.handle_extension_event(
        "zzz-provider",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(
            tau_proto::ProviderModelsDeclared { models: vec![info] },
        )),
    )
    .expect("route move");
    assert_eq!(
        h.provider_runtime.model_routes[&prompt.model],
        crate::test_connection_id("zzz-provider")
    );
    park_asset_request(&mut h, &prompt);
    release_request(&mut h);
    let calls = nested_calls(&h, "outer", "scoped_asset");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get(&calls[0]),
        Some(&owner)
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn scoped_exec_rechecks_role_and_connection_at_admission() {
    for replace in [false, true] {
        let td = TempDir::new().expect("directory");
        let mut h = setup_assets(td.path());
        let prompt = start_exec_prompt(&mut h, true);
        park_asset_request(&mut h, &prompt);
        let expected = if replace {
            let registry = &mut h.tool_routing.registry;
            let provider = registry.resolve_provider("scoped_asset").expect("provider");
            let tool = provider.tool.clone();
            let owner = provider.connection_id.clone();
            assert!(registry.unregister(&owner, "scoped_asset"));
            registry.register(&crate::test_connection_id("assets"), tool);
            "tool backing changed"
        } else {
            let role = h.role_name_for_agent_id(&prompt.agent_id);
            h.config
                .available_roles
                .get_mut(&role)
                .expect("role")
                .disable_tools
                .push(ToolName::new("render_asset"));
            "current role does not enable this tool"
        };
        assert_denied(&mut h, expected);
        h.shutdown().expect("shutdown");
    }
}

fn assert_denied(h: &mut Harness, expected: &str) {
    release_request(h);
    drive(h, 1);
    assert!(!event_log_contains_any_source(
        h,
        |e| matches!(e,Event::ToolStarted(s) if s.parent_call_id.is_some())
    ));
    assert!(event_log_contains_any_source(
        h,
        |e| matches!(e,Event::ProviderToolError(e) if e.call_id.as_str()=="outer" && e.message.contains(expected))
    ));
}

#[test]
fn scoped_exec_rechecks_projected_web_candidate_at_admission() {
    let td = TempDir::new().expect("directory");
    let mut h = lite_harness(td.path());
    let prompt = start_exec_prompt(&mut h, true);
    park_request(
        &mut h,
        &prompt,
        "web_search_external",
        "tool=import_tool('functions','web_search_external')\nawait tool(query='example')",
    );
    let role = h.role_name_for_agent_id(&prompt.agent_id);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .web_tools = lite_policy(false);
    assert_denied(&mut h, "current role does not enable this tool");
    h.shutdown().expect("shutdown");
}

use serde_json::json;

use super::*;
use crate::harness::interception::preserve_tool_start_authority;
use crate::harness::tests::dispatch::shared_test_tool_spec;

#[test]
fn native_handoff_confirms_exact_slot_before_exposing_a_worker_tool() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    let backing = ToolName::new("acp_prompt");
    let scoped = ToolName::new("acp_conversation");
    let mut role = h.config.available_roles["engineer"].clone();
    role.disable_tools = vec![backing.clone()];
    h.config.available_roles.insert("worker".into(), role);
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("engineer role")
        .enable_tools = vec![backing.clone()];
    configure_main_role(&mut h, "engineer");
    let main = h
        .ensure_main_agent()
        .expect("main creation")
        .expect("main available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "worker");
    let connection = crate::test_connection_id("bridge");
    let sink =
        connect_ready_configured_extension(&mut h, "bridge", "bridge", tau_proto::ClientKind::Tool);
    h.tool_routing
        .registry
        .register(&connection, shared_test_tool_spec(backing.as_str()));
    let mut tool = shared_test_tool_spec(scoped.as_str());
    tool.enabled_by_default = false;
    tool.tags.push(tau_proto::ToolTag::new("live-handoff"));
    tool.parameters = Some(
        json!({"type":"object","properties":{"worker":{"type":"string"},"mode":{"enum":["continue","close"]}},"required":["worker","mode"]}),
    );
    h.tool_routing.registry.register(&connection, tool.clone());
    let r = resource(
        &main,
        &["conversation", "nonce-A"],
        RouteLifetime::Live {
            incarnation: "nonce-A".into(),
        },
    );
    let slot = HandoffSlot {
        resource: r.clone(),
        alias: "test".into(),
        backing: backing.clone(),
        scoped: scoped.clone(),
    };
    let request =
        |h: &mut Harness, request| rpc(h, &sink, ChannelRouteOperation::Handoff { request });
    assert_eq!(
        request(&mut h, HandoffRequest::Advertise { slot: slot.clone() }),
        ChannelRouteOutcome::Updated
    );
    let assign = json!({"operation":"assign","purpose":"Triage incoming reports","source":r.locator.message_address(),"target":worker});
    let transfer = |h: &mut Harness, args| {
        control(h, &main, args);
        sink.lock()
            .expect("sink")
            .drain(..)
            .find_map(|f| match f.frame {
                HarnessOutputMessage::HandoffInvoke(i) => Some(*i),
                _ => None,
            })
            .expect("direct control")
    };
    let finish = |h: &mut Harness, i: &HandoffInvoke, error: Option<&str>| {
        request(
            h,
            HandoffRequest::Finish {
                attempt: i.attempt,
                error: error.map(str::to_owned),
            },
        )
    };
    let surface = |h: &Harness| {
        let mut specs = Vec::new();
        h.project_handoff_tools(Some(&worker), &mut specs);
        specs
    };
    let first = transfer(&mut h, assign.clone());
    assert!(surface(&h).is_empty());
    assert_eq!(
        finish(&mut h, &first, Some("busy")),
        ChannelRouteOutcome::Updated
    );
    assert!(surface(&h).is_empty());
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("loaded worker")
            .has_route_notice(first.binding.generation)
    );
    let second = transfer(&mut h, assign.clone());
    assert_eq!(second.binding.revision, 0);
    assert_eq!(finish(&mut h, &second, None), ChannelRouteOutcome::Updated);
    assert!(matches!(
        finish(&mut h, &first, None),
        ChannelRouteOutcome::Rejected { .. }
    ));
    assert_worker_receipt(
        &h,
        &worker,
        &main,
        second.binding.generation,
        &format!(
            "{} (worker selector: {})",
            r.locator.message_address(),
            second.binding.selector()
        ),
    );
    let selector = second.binding.selector();
    assert_eq!(
        surface(&h)[0].parameters.as_ref().expect("worker schema")["properties"]["worker"]["enum"],
        json!([selector])
    );
    assert!(
        h.resolve_enabled_tool_spec_for_agent(&backing, &worker)
            .is_none()
    );
    let args = tau_proto::json_to_cbor(&json!({"worker":selector,"mode":"continue"}));
    let proof = h
        .native_invocation_binding(&worker, &tool, &args)
        .expect("permitted")
        .expect("scoped proof");
    assert_eq!(proof.revision, 1);
    assert_eq!(proof.target.member.agent, worker);
    let started = tau_proto::ToolStarted {
        model_visible_name: None,
        call_id: "worker-turn".into(),
        tool_name: scoped.clone(),
        arguments: args.clone(),
        agent_id: worker.clone(),
        originator: Default::default(),
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy {
            live_handoff: Some(proof.clone()),
            ..Default::default()
        },
    };
    let admitted = Event::ToolStarted(started.clone());
    let mut legacy = started;
    legacy.invocation_policy.live_handoff = None;
    let ordinary = Event::ToolStarted(legacy.clone());
    legacy.call_id = "other-call".into();
    let mut replaced = Event::ToolStarted(legacy);
    preserve_tool_start_authority(&admitted, &mut replaced);
    assert_eq!(replaced, admitted);
    preserve_tool_start_authority(&ordinary, &mut replaced);
    assert_eq!(replaced, ordinary);
    assert!(h.native_invocation_binding(&main, &tool, &args).is_err());
    let clear = json!({"operation":"clear","generation":proof.generation});
    let busy = transfer(&mut h, clear.clone());
    assert_eq!(busy.binding, *proof);
    assert!(busy.reclaim);
    assert_eq!(
        finish(&mut h, &busy, Some("busy")),
        ChannelRouteOutcome::Updated
    );
    assert!(h.native_invocation_binding(&worker, &tool, &args).is_ok());
    let reclaim = transfer(&mut h, clear);
    assert_eq!(finish(&mut h, &reclaim, None), ChannelRouteOutcome::Updated);
    let again = transfer(&mut h, assign);
    assert_eq!(again.binding.revision, 2);
    assert_eq!(finish(&mut h, &again, None), ChannelRouteOutcome::Updated);
    assert!(h.native_invocation_binding(&worker, &tool, &args).is_err());
    assert!(
        h.session_runtime
            .store
            .session(h.session_runtime.current_session_id.as_str())
            .expect("session store")
            .channel_routes()
            .is_empty()
    );
    let lost = transfer(
        &mut h,
        json!({"operation":"clear","generation":again.binding.generation}),
    );
    let deadline = h.next_handoff_deadline().expect("control deadline");
    h.process_extension_deadlines_at(deadline, deadline);
    assert!(h.next_handoff_deadline().is_none());
    assert!(matches!(
        finish(&mut h, &lost, None),
        ChannelRouteOutcome::Rejected { .. }
    ));
    assert!(surface(&h).is_empty());
}

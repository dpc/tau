//! Exercise native redelivery across the SDK wire and the serialized
//! publication cut.
use tau_client::{ChannelRouteClient, ManualRuntimeInput, TauExtensionRunner};
use tau_proto::{HarnessInputReader, HarnessOutputWriter, MessageAcceptanceOutcome as Outcome};

use super::*;
use crate::extension::ExtensionState;

struct Bridge;
impl tau_client::TauExtension for Bridge {
    type State = ();
    fn name(&self) -> &'static str {
        "bridge"
    }
    fn register(self, builder: &mut tau_client::ExtensionBuilder<()>) {
        builder.message_bridge();
    }
}

fn admit(resource: &RouteResource) -> ChannelRouteOperation {
    ChannelRouteOperation::Admit {
        resource: resource.clone(),
        occurrence: NativeOccurrence {
            message_id: tau_proto::MessageFactId::new("native-42"),
            namespace: [4; 32],
            content: [1; 32],
        },
    }
}

fn pin(
    h: &Harness,
    resource: &RouteResource,
    outcome: ChannelRouteOutcome,
    id: &str,
) -> PinnedMessageAcceptance {
    let ChannelRouteOutcome::Reconciled {
        connection,
        endpoint,
        owner: owner @ ReconciledOwner::Selected { .. },
    } = outcome
    else {
        panic!("expected selection, got {outcome:?}")
    };
    let mut report = native_report(
        resource,
        &endpoint,
        tau_proto::MessageFactId::new("native-42"),
    );
    report.delivery_delay = Some(Duration::from_secs(60));
    PinnedMessageAcceptance {
        connection,
        endpoint,
        reconciliation: Some(owner.pin()),
        request: tau_proto::MessageAcceptanceRequest {
            request_id: id.into(),
            session_id: h.session_runtime.current_session_id.clone(),
            mode: tau_proto::MessageAcceptanceMode::AcceptNew,
            report,
        },
    }
}

fn intercept(h: &mut Harness) {
    connect_test_tool(h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
}
fn release(h: &mut Harness) {
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("resume publication");
}

/// Two concurrent retries agree on one pin even though current policy changes.
/// Both SDK requests and both directed replies cross the real CBOR boundary.
#[test]
fn sdk_admits_unseen_input_once_across_reassignment() {
    let dir = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let lane = resource(&main, &["infra"], RouteLifetime::Stable);
    let source = crate::test_connection_id("bridge");
    let sink =
        connect_ready_configured_extension(&mut h, "bridge", "bridge", tau_proto::ClientKind::Tool);
    h.extensions.entries.get_mut(&source).expect("bridge").state = ExtensionState::Spawning;
    let (client, server) = UnixStream::pair().expect("pair");
    let timeout = Duration::from_secs(5);
    server.set_read_timeout(Some(timeout)).expect("timeout");
    let mut runtime = TauExtensionRunner::new(Bridge)
        .start_manual_loop_deferred_startup(client.try_clone().expect("reader"), client, ())
        .expect("hello");
    let mut reader = HarnessInputReader::new(server.try_clone().expect("reader"));
    let mut writer = HarnessOutputWriter::new(server);
    let mut dispatch = |h: &mut Harness| {
        h.handle_extension_message(
            &source,
            reader.read_message().expect("frame").expect("input"),
        )
        .expect("dispatch")
    };
    let mut reply = |runtime: &mut tau_client::ManualExtensionRuntime<()>| {
        let frame = sink
            .lock()
            .expect("sink")
            .drain(..)
            .find(|f| {
                matches!(
                    f.frame,
                    HarnessOutputMessage::Configure(_)
                        | HarnessOutputMessage::ChannelRouteResult(_)
                        | HarnessOutputMessage::MessageAcceptanceResult(_)
                )
            })
            .expect("directed output");
        writer.write_message(&frame.frame).expect("reply");
        let ManualRuntimeInput::Message(msg) = runtime.recv_timeout(timeout).expect("read") else {
            panic!("missing reply")
        };
        msg
    };
    dispatch(&mut h);
    let HarnessOutputMessage::Configure(config) = reply(&mut runtime) else {
        panic!("configure")
    };
    let version = config.harness_protocol_version;
    runtime
        .dispatch_one(HarnessOutputMessage::Configure(config))
        .expect("apply config");
    runtime.startup_ready(None).expect("ready");
    dispatch(&mut h);
    let sdk = ChannelRouteClient::new(runtime.handle());
    let session = h.session_runtime.current_session_id.clone();
    assert!(
        sdk.start(
            session.clone(),
            admit(&lane),
            Some(tau_proto::ProtocolVersion::new(29, 41))
        )
        .is_err()
    );
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: lane.clone()
            }
        ),
        ChannelRouteOutcome::Updated
    );
    let mut select = |h: &mut Harness| {
        let id = sdk
            .start(session.clone(), admit(&lane), version)
            .expect("admit");
        dispatch(h);
        let HarnessOutputMessage::ChannelRouteResult(result) = reply(&mut runtime) else {
            panic!("selection")
        };
        assert_eq!(result.request_id, id);
        result.outcome
    };
    let first = select(&mut h);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"assign","purpose":"Next shift","source":lane.locator,"target":worker}),
    );
    assert!(
        matches!(rpc(&mut h,&sink,ChannelRouteOperation::SelectFresh {resource:lane.clone()}),ChannelRouteOutcome::Assigned {target,..} if target.member.agent==worker)
    );
    assert_eq!(first, select(&mut h));
    let cid = &h.agent_runtime.agent_registry.agent_routes[&main].clone();
    let wakes = |h: &Harness| {
        h.agent_runtime.agent_registry.agents[cid]
            .dispatch
            .pending_message_wakes
            .len()
    };
    let before = wakes(&h);
    intercept(&mut h);
    for id in ["first", "repeat"] {
        let request = pin(&h, &lane, first.clone(), id);
        assert_eq!(request.endpoint.member.agent, main);
        sdk.accept_pinned(request, version)
            .expect("pinned acceptance");
        dispatch(&mut h);
    }
    for (id, duplicate) in [("first", false), ("repeat", true)] {
        release(&mut h);
        let HarnessOutputMessage::MessageAcceptanceResult(result) = reply(&mut runtime) else {
            panic!("acceptance")
        };
        assert_eq!(result.request_id, id);
        assert_eq!(result.outcome, Outcome::Accepted { duplicate });
    }
    assert_eq!(wakes(&h), before + 1);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|e| matches!(e, Event::MessageDelivered(_)))
            .count(),
        1
    );
    drop(sdk);
    runtime.finish().expect("finish");
}

/// Retire just the routing connection while interception is outstanding so
/// neither the ordinary instance fence nor a changed binding can mask nonce
/// reuse.
#[test]
fn disconnect_during_interception_fences_equal_and_different_replacements() {
    for same_target in [true, false] {
        let dir = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(dir.path()).expect("harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("load").expect("main");
        let sink = connect(&mut h);
        let other =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
        let mut lane = resource(&main, &["infra"], RouteLifetime::Stable);
        let first = rpc(&mut h, &sink, admit(&lane));
        let stale = pin(&h, &lane, first, "stale");
        let source = stale.connection.clone();
        intercept(&mut h);
        h.handle_extension_message(
            &source,
            HarnessInputMessage::PinnedMessageAcceptance(Box::new(stale)),
        )
        .expect("delayed acceptance");
        h.extensions.channel_routes.disconnect(&source);
        if !same_target {
            lane.ordinary = other;
        }
        let next = rpc(&mut h, &sink, admit(&lane));
        let current = pin(&h, &lane, next, "current");
        assert_eq!(current.endpoint.member.agent, lane.ordinary);
        release(&mut h);
        let outcome = || {
            sink.lock()
                .expect("sink")
                .drain(..)
                .find_map(|f| match f.frame {
                    HarnessOutputMessage::MessageAcceptanceResult(r) => Some(r.outcome),
                    _ => None,
                })
                .expect("acceptance")
        };
        assert!(matches!(outcome(), Outcome::Unknown { .. }));
        h.handle_extension_message(
            &source,
            HarnessInputMessage::PinnedMessageAcceptance(Box::new(current)),
        )
        .expect("retry");
        release(&mut h);
        assert_eq!(outcome(), Outcome::Accepted { duplicate: false });
        let events = event_log_events(&h);
        let deliveries = events
            .iter()
            .filter_map(|e| match e {
                Event::MessageDelivered(m) => Some(m.agent_id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(deliveries, [lane.ordinary.as_str()]);
    }
}

/// Check authority, correlation, session, protocol and pin mode before nonce
/// lookup.
#[test]
fn invalid_pinned_requests_are_rejected_before_nonce_lookup() {
    let dir = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let sink = connect(&mut h);
    let lane = resource(&main, &["infra"], RouteLifetime::Stable);
    let first = rpc(&mut h, &sink, admit(&lane));
    let stale = pin(&h, &lane, first, "stale");
    let source = stale.connection.clone();
    h.extensions.channel_routes.disconnect(&source);
    let next = rpc(&mut h, &sink, admit(&lane));
    let current = pin(&h, &lane, next, "current");
    let cid = h.agent_runtime.agent_registry.agent_routes[&main].clone();
    let wakes = |h: &Harness| {
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len()
    };
    let before = wakes(&h);
    let submit = |h: &mut Harness, pinned: PinnedMessageAcceptance| {
        let id = pinned.request.request_id.clone();
        h.handle_extension_message(
            &source,
            HarnessInputMessage::PinnedMessageAcceptance(Box::new(pinned)),
        )
        .expect("dispatch");
        sink.lock()
            .expect("sink")
            .drain(..)
            .find_map(|f| match f.frame {
                HarnessOutputMessage::MessageAcceptanceResult(r) => {
                    assert_eq!(r.request_id, id);
                    Some(r.outcome)
                }
                _ => None,
            })
    };
    let reject = |h: &mut Harness, attempt| {
        let result = submit(h, attempt);
        assert!(
            matches!(result, Some(Outcome::Rejected { .. })),
            "{result:?}"
        );
    };
    assert!(matches!(
        submit(&mut h, stale.clone()),
        Some(Outcome::Unknown { .. })
    ));
    for mut attempt in [current.clone(), stale.clone()] {
        attempt.request.session_id = "other-session".parse().expect("session");
        reject(&mut h, attempt);
    }
    for id in [String::new(), "a".repeat(129)] {
        let mut attempt = stale.clone();
        attempt.request.request_id = id;
        reject(&mut h, attempt);
    }
    let mut retained = current.clone();
    retained.reconciliation = Some(ReconciliationPin::Retained {
        observation: tau_proto::ObservationId::random(),
    });
    reject(&mut h, retained);

    h.extensions
        .entries
        .get_mut(&source)
        .expect("bridge")
        .peer_capabilities
        .clear();
    reject(&mut h, stale);
    h.extensions
        .entries
        .get_mut(&source)
        .expect("bridge")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::MessageBridge);
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::ProtocolVersion::new(29, 41));
    reject(&mut h, current.clone());
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::ProtocolVersion::new(29, 12));
    assert!(submit(&mut h, current).is_none());
    assert_eq!(wakes(&h), before);
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|e| matches!(e, Event::MessageDelivered(_)))
    );
}

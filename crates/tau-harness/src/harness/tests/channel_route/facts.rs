//! Only a live native owner may publish a subsequent observation.

use super::*;

pub(super) fn edit(base: &NativeBaseWitness, text: &str) -> ChannelRouteOperation {
    edit_with_data(base, text, 0.0)
}

fn edit_with_data(base: &NativeBaseWitness, text: &str, data: f64) -> ChannelRouteOperation {
    let mut report = tau_proto::MessageEdited::new(
        tau_proto::RawMessagePublisherId::new(base.publisher.as_str()),
        tau_proto::MessageAgentTarget::new(base.endpoint.member.agent.as_str()),
        tau_proto::MessageFactRef {
            publisher_extension_id: tau_proto::RawMessagePublisherId::new(base.publisher.as_str()),
            message_id: base.message_id.clone(),
        },
        None,
        None,
        text,
    );
    report.delivery_delay = Some(Duration::MAX);
    report.extension_data = tau_proto::MessageExtensionData::new(tau_proto::CborValue::Float(data))
        .expect("valid CBOR float");
    ChannelRouteOperation::PublishMutation {
        base: Box::new(base.clone()),
        report: Box::new(NativeMutation::Edited(report)),
    }
}

/// Clear leaves the original live base intact. Each edit is a distinct
/// observation; retiring the receipt while interception is parked wins before
/// canonical append and replay cannot mint a replacement.
#[test]
fn directed_edits_follow_the_committed_base_until_retirement() {
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let resource = resource(&main, &["infra"], RouteLifetime::Stable);
    let id = tau_proto::MessageFactId::new("edited-id");
    let reconcile = |h: &mut Harness, sink: &_, intent| {
        rpc(
            h,
            sink,
            ChannelRouteOperation::Reconcile {
                resource: resource.clone(),
                occurrence: NativeOccurrence {
                    message_id: id.clone(),
                    namespace: [1; 32],
                    content: [2; 32],
                },
                intent,
            },
        )
    };
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: resource.clone()
            }
        ),
        ChannelRouteOutcome::Updated
    );
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"assign","purpose":"Triage incoming reports","source":resource.locator,"target":worker}),
    );
    let ChannelRouteOutcome::Reconciled {
        endpoint,
        connection,
        owner,
    } = reconcile(&mut h, &sink, ReconciliationIntent::ProvenFirst)
    else {
        panic!("live selection")
    };
    let ReconciledOwner::Selected {
        delegation: Some(delegation),
        ..
    } = &owner
    else {
        panic!("assigned")
    };
    let base = publish_receipt(
        &mut h,
        &sink,
        &resource,
        &connection,
        &endpoint,
        Some(owner.pin()),
        id.clone(),
    )
    .witness
    .expect("committed receipt");
    assert_eq!(base.endpoint.member.agent, worker);
    assert_eq!(base.kind, NativeBaseKind::Delivered);
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(worker.as_str())
            .expect("worker journal")
            .iter()
            .any(|r| r.observation_id == base.observation
                && matches!(&r.event, Event::MessageDelivered(m) if m.message_id == id))
    );
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"clear","generation":delegation.generation}),
    );
    let ChannelRouteOutcome::Reconciled { owner, .. } =
        reconcile(&mut h, &sink, ReconciliationIntent::PositivesOnly)
    else {
        panic!("retained selection")
    };
    let duplicate = publish_receipt(
        &mut h,
        &sink,
        &resource,
        &connection,
        &endpoint,
        Some(owner.pin()),
        id.clone(),
    );
    assert_eq!(
        duplicate.outcome,
        tau_proto::MessageAcceptanceOutcome::Accepted { duplicate: true }
    );
    assert_eq!(duplicate.witness.as_ref(), Some(&base));
    let mut observations = Vec::new();
    for text in ["first edit", "second edit"] {
        let ChannelRouteOutcome::Published {
            observation,
            witness: None,
        } = rpc(&mut h, &sink, edit_with_data(&base, text, f64::NAN))
        else {
            panic!("edit")
        };
        observations.push(observation);
    }
    assert_ne!(observations[0], observations[1]);
    let mut forged = base.clone();
    forged.kind = NativeBaseKind::Sent;
    assert_eq!(
        rpc(&mut h, &sink, edit(&forged, "forged")),
        ChannelRouteOutcome::Unknown
    );
    connect_test_tool(&mut h, "park");
    h.handle_extension_event(
        "park",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::MESSAGE_EDITED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_message(
        &connection,
        HarnessInputMessage::ChannelRouteRequest(Box::new(ChannelRouteRequest {
            request_id: "parked".into(),
            session_id: base.session.clone(),
            operation: edit(&base, "retired"),
        })),
    )
    .expect("submit edit");
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::RetireBase { base: base.clone() }
        ),
        ChannelRouteOutcome::Updated
    );
    h.handle_extension_event(
        "park",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release interceptor");
    assert!(sink.lock().expect("sink").drain(..).any(|f| matches!(f.frame,HarnessOutputMessage::ChannelRouteResult(r) if r.request_id=="parked" && r.outcome == ChannelRouteOutcome::Unknown)));
    for (agent, expected) in [(&main, Vec::new()), (&worker, observations)] {
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("recipient journal");
        let edits: Vec<_> = records
            .iter()
            .filter(|r| matches!(&r.event, Event::MessageEdited(m) if m.target.message_id == id && matches!(m.extension_data.value(),tau_proto::CborValue::Float(n) if n.is_nan())))
            .map(|r| r.observation_id)
            .collect();
        assert_eq!(edits, expected);
    }
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let sink = connect(&mut h);
    assert_eq!(
        rpc(&mut h, &sink, edit(&base, "replayed")),
        ChannelRouteOutcome::Unknown
    );
}

/// Final admission is later than native admission. Park a real canonical
/// publication across each change and check both the directed outcome and
/// the exact worker/main journals.
#[test]
fn directed_edits_recheck_original_runtimes_after_interception() {
    for cut in [
        "clear",
        "signed_zero",
        "replace_worker",
        "lose_main",
        "reconnect",
        "session",
    ] {
        let dir = TempDir::new().expect("state directory");
        let mut h = quiet_provider_harness(dir.path()).expect("launch");
        configure_main_role(&mut h, "engineer");
        let main = h
            .ensure_main_agent()
            .expect("load")
            .expect("canonical main");
        let worker =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
        let sink = connect(&mut h);
        let resource = resource(
            &main,
            &["room"],
            RouteLifetime::Live {
                incarnation: "epoch".into(),
            },
        );
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: resource.clone(),
            },
        );
        control(
            &mut h,
            &main,
            serde_json::json!({"operation":"assign","purpose":"Triage incoming reports","source":resource.locator,"target":worker}),
        );
        let id = tau_proto::MessageFactId::new("observed");
        let ChannelRouteOutcome::Reconciled {
            endpoint,
            connection,
            owner,
        } = rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: resource.clone(),
                occurrence: NativeOccurrence {
                    message_id: id.clone(),
                    namespace: [3; 32],
                    content: [4; 32],
                },
                intent: ReconciliationIntent::ProvenFirst,
            },
        )
        else {
            panic!("selection")
        };
        let ReconciledOwner::Selected {
            delegation: Some(delegation),
            ..
        } = &owner
        else {
            panic!("assignment")
        };
        let base = publish_receipt(
            &mut h,
            &sink,
            &resource,
            &connection,
            &endpoint,
            Some(owner.pin()),
            id.clone(),
        )
        .witness
        .expect("live receipt");
        connect_test_tool(&mut h, "park");
        h.handle_extension_event(
            "park",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::MESSAGE_EDITED)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
        h.handle_extension_message(
            &connection,
            HarnessInputMessage::ChannelRouteRequest(Box::new(ChannelRouteRequest {
                request_id: "parked".into(),
                session_id: base.session.clone(),
                operation: edit(&base, "original"),
            })),
        )
        .expect("submit edit");
        match cut {
            "signed_zero" => {}
            "clear" => {
                control(
                    &mut h,
                    &main,
                    serde_json::json!({"operation":"clear","generation":delegation.generation}),
                );
            }
            "replace_worker" => {
                h.agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(&worker)
                    .expect("worker runtime")
                    .identity
                    .runtime_incarnation += 1;
            }
            "lose_main" => h.remove_agent(&main),
            "reconnect" => {
                h.extensions
                    .entries
                    .get_mut(&connection)
                    .expect("bridge entry")
                    .instance_id = tau_proto::ExtensionInstanceId::new(999)
            }
            "session" => {
                h.session_runtime.current_session_generation = h
                    .session_runtime
                    .current_session_generation
                    .saturating_next()
            }
            _ => unreachable!(),
        }
        // An immutable interceptor substitution may preserve the original;
        // it can never publish the supplied target or text.
        let text = if cut == "signed_zero" {
            "original"
        } else {
            "substituted"
        };
        let ChannelRouteOperation::PublishMutation { report, .. } =
            edit_with_data(&base, text, -0.0)
        else {
            unreachable!()
        };
        let NativeMutation::Edited(mut replacement) = *report else {
            unreachable!()
        };
        if cut != "signed_zero" {
            replacement.agent_id = tau_proto::MessageAgentTarget::new(main.as_str());
        }
        let replacement = Event::MessageEdited(replacement.with_publisher(base.publisher.clone()));
        h.handle_extension_event(
            "park",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(replacement))),
            })),
        )
        .expect("release interceptor");
        let outcome = sink
            .lock()
            .expect("sink")
            .drain(..)
            .find_map(|f| match f.frame {
                HarnessOutputMessage::ChannelRouteResult(r) if r.request_id == "parked" => {
                    Some(r.outcome)
                }
                _ => None,
            });
        let expected = match (cut, outcome) {
            ("clear" | "signed_zero", Some(ChannelRouteOutcome::Published { observation, .. })) => {
                vec![(observation, "original".to_owned())]
            }
            ("reconnect" | "session", None) => vec![],
            (_, Some(ChannelRouteOutcome::Unknown)) if !matches!(cut, "clear" | "signed_zero") => {
                vec![]
            }
            (_, out) => panic!("unexpected {cut}: {out:?}"),
        };
        for (agent, edits) in [(&main, vec![]), (&worker, expected)] {
            let actual: Vec<_> = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent.as_str())
                .expect("recipient journal")
                .into_iter()
                .filter_map(|r| match r.event {
                    Event::MessageEdited(m) => {
                        assert!(matches!(m.extension_data.value(),tau_proto::CborValue::Float(n) if n.to_bits() == 0.0_f64.to_bits()));
                        Some((r.observation_id, m.text))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(actual, edits, "{cut} {agent}");
        }
    }
}

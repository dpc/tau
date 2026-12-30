//! Publication-failure and provenance coverage for generic passive output.

use super::*;
use crate::event::HarnessEvent;

/// A canonical append that is dropped or rejected by storage must produce an
/// operation-correlated failure, with no context and no inference activation.
#[test]
fn passive_context_publication_failures_are_not_execution_retries() {
    for intercept in [false, true] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Tool);
        if intercept {
            connect_test_tool(&mut h, "passive-interceptor");
            h.handle_extension_event(
                "passive-interceptor",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::AGENT_PASSIVE_CONTEXT_APPENDED,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register");
        } else {
            reject_semantic_admissions(&h, 1);
        }
        h.handle_extension_event_inner(
            &crate::test_connection_id("writer"),
            Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
                kind: tau_proto::PassiveContextKind::ExtensionOutput,
                inference_activation: true,
                session_id: h.session_runtime.current_session_id.clone(),
                agent_id,
                operation_id: "failure-1".to_owned(),
                body: "already completed external operation".to_owned(),
            }),
        )
        .expect("request");
        if intercept {
            h.handle_extension_event(
                "passive-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Drop,
                })),
            )
            .expect("drop");
        }
        let events = event_log_events(&h);
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::AgentPassiveContextAppended(_) | Event::AgentPromptStarted(_)
        )));
        assert!(events.iter().any(|event| matches!(
            event, Event::ExtPassiveContextAppendResult(result)
                if result.operation_id == "failure-1"
                    && matches!(result.outcome, tau_proto::PassiveContextAppendOutcome::Failed { .. })
        )));
        h.shutdown().expect("shutdown");
    }
}

/// A configured peer cannot bypass request attribution by emitting a canonical
/// fact.
#[test]
fn passive_context_canonical_output_is_harness_owned() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Core);
    let operation_id = "peer-canonical-append";
    h.handle_extension_event(
        "writer",
        TestProtocolItem::Event(Event::AgentPassiveContextAppended(
            tau_proto::AgentPassiveContextAppended {
                kind: tau_proto::PassiveContextKind::ExtensionOutput,
                inference_activation: false,
                session_id: h.session_runtime.current_session_id.clone(),
                agent_id: agent_id.clone(),
                publisher: "writer".parse().expect("publisher"),
                operation_id: operation_id.to_owned(),
                text: "unsolicited canonical output".to_owned(),
                body_identity: None,
            },
        )),
    )
    .expect("reject peer fact");
    let is_peer_append = |event: &Event| matches!(event, Event::AgentPassiveContextAppended(fact) if fact.operation_id == operation_id);
    assert!(!event_log_events(&h).iter().any(is_peer_append));
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("accepted agent history");
    assert!(!history.iter().any(|record| is_peer_append(&record.event)));
    h.shutdown().expect("shutdown");
}

/// An interceptor sees the genuine canonical append but cannot rewrite it.
#[test]
fn passive_context_canonical_output_is_immutable() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Core);
    let interceptor = connect_test_tool(&mut h, "passive-interceptor");
    h.handle_extension_event(
        "passive-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PASSIVE_CONTEXT_APPENDED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register");
    h.handle_extension_event_inner(
        &crate::test_connection_id("writer"),
        Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
            kind: tau_proto::PassiveContextKind::ExtensionOutput,
            inference_activation: false,
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            operation_id: "immutable-1".to_owned(),
            body: "original output".to_owned(),
        }),
    )
    .expect("request");
    let (Event::AgentPassiveContextAppended(original), _) = intercepted_payload(&interceptor)
    else {
        panic!("expected canonical append interception");
    };
    assert_eq!(original.publisher.as_str(), "writer");
    assert_eq!(original.agent_id, agent_id);
    assert_eq!(original.operation_id, "immutable-1");
    assert!(original.text.contains("original output"));
    let forged = Event::AgentPassiveContextAppended(tau_proto::AgentPassiveContextAppended {
        publisher: "pretend".parse().expect("publisher"),
        operation_id: "forged".to_owned(),
        text: "forged output".to_owned(),
        ..original.clone()
    });
    h.handle_extension_event(
        "passive-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(forged))),
        })),
    )
    .expect("replace");
    let committed = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPassiveContextAppended(fact) => Some(fact),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(committed, [original]);
    h.shutdown().expect("shutdown");
}

/// Passive request interception can edit the body but cannot change its
/// recipient or operation identity, including across storage policies.
#[test]
fn passive_context_interception_preserves_request_identity_and_privacy() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let debug_path = h
        .enable_debug_log(&tmp.path().join("debug"))
        .expect("enable debug log");
    let session_id = h.session_runtime.current_session_id.clone();
    let cid = ensure_test_user_agent(&mut h);
    let durable = durable_agent_id_for_conversation(&h, &cid);
    h.handle_ui_create_agent_from(
        &crate::test_connection_id("ui-create-test"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "create-private-recipient".to_owned(),
            literal: false,
            session_id: session_id.clone(),
            role: "engineer".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: None,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
            parent_agent: None,
            ephemeral: true,
        },
    )
    .expect("create ephemeral agent");
    let ephemeral = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(started) if started.ephemeral => Some(started.agent_id),
            _ => None,
        })
        .expect("ephemeral agent id");

    let writer = crate::test_connection_id("writer");
    connect_ready_configured_extension(&mut h, "writer", "publisher", tau_proto::ClientKind::Tool);
    let control = tau_proto::ExtPassiveContextAppendRequest {
        kind: tau_proto::PassiveContextKind::ExtensionOutput,
        inference_activation: false,
        session_id: session_id.clone(),
        agent_id: durable.clone(),
        operation_id: "durable-control".to_owned(),
        body: "durable output control marker".to_owned(),
    };
    h.handle_extension_event_inner(
        &writer,
        Event::ExtPassiveContextAppendRequest(control.clone()),
    )
    .expect("publish durable control");

    connect_test_tool(&mut h, "passive-interceptor");
    h.handle_extension_event(
        "passive-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::EXT_PASSIVE_CONTEXT_APPEND_REQUEST,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register request interception");

    let original_body = "private passive original marker";
    let edited_body = "private passive edited marker";
    let operation_ids = [
        "private-passive-agent",
        "private-passive-session",
        "private-passive-operation",
        "private-passive-kind",
        "private-passive-activation",
        "private-passive-body",
    ];
    for operation_id in operation_ids {
        let request = tau_proto::ExtPassiveContextAppendRequest {
            agent_id: ephemeral.clone(),
            operation_id: operation_id.to_owned(),
            body: original_body.to_owned(),
            ..control.clone()
        };
        let mut replacement = request.clone();
        match operation_id {
            "private-passive-agent" => replacement.agent_id = durable.clone(),
            "private-passive-session" => {
                replacement.session_id = "other-session".parse().expect("session id");
            }
            "private-passive-operation" => {
                replacement.operation_id = "private-passive-rewritten-id".to_owned();
            }
            "private-passive-kind" => {
                replacement.kind = tau_proto::PassiveContextKind::UserCommandOutput;
            }
            "private-passive-activation" => replacement.inference_activation = true,
            "private-passive-body" => replacement.body = edited_body.to_owned(),
            _ => unreachable!(),
        }
        h.handle_extension_event_inner(&writer, Event::ExtPassiveContextAppendRequest(request))
            .expect("publish passive request");
        let reply = InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::ExtPassiveContextAppendRequest(
                replacement,
            )))),
        };
        h.log_event(&HarnessEvent::from_connection_for_test(
            crate::test_connection_id("passive-interceptor"),
            tau_proto::HarnessInputMessage::InterceptReply(reply.clone()),
        ));
        h.handle_extension_event(
            "passive-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(reply)),
        )
        .expect("handle replacement");
    }

    let appends = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(ephemeral.as_str())
        .expect("in-memory agent journal");
    let appends = appends
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPassiveContextAppended(appended) => Some(appended),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        appends
            .iter()
            .map(|fact| fact.operation_id.as_str())
            .collect::<Vec<_>>(),
        operation_ids
    );
    for fact in appends {
        assert_eq!(fact.session_id, session_id);
        assert_eq!(fact.agent_id, ephemeral);
        assert_eq!(fact.publisher.as_str(), "publisher");
        assert_eq!(fact.kind, tau_proto::PassiveContextKind::ExtensionOutput);
        assert!(!fact.inference_activation, "{fact:?}");
        let expected_body = if fact.operation_id == "private-passive-body" {
            edited_body
        } else {
            original_body
        };
        assert!(fact.text.contains(expected_body), "{fact:?}");
    }
    let results = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ExtPassiveContextAppendResult(result)
                if result.operation_id != control.operation_id =>
            {
                Some(result)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results
            .iter()
            .map(|result| result.operation_id.as_str())
            .collect::<Vec<_>>(),
        operation_ids
    );
    for result in results {
        assert_eq!(result.session_id, session_id);
        assert_eq!(result.agent_id, ephemeral);
        assert_eq!(result.publisher.as_str(), "publisher");
        assert_eq!(
            result.outcome,
            tau_proto::PassiveContextAppendOutcome::Committed
        );
    }

    let debug = std::fs::read_to_string(debug_path).expect("read debug log");
    assert!(debug.contains(&control.body));
    assert!(!debug.contains("private passive"));
    assert!(!debug.contains("private-passive-"));

    h.shutdown().expect("shutdown");
    assert!(
        !tmp.path().join("agents").join(ephemeral.as_str()).exists(),
        "ephemeral agent must not create an agent directory"
    );
    let durable_journal = tau_core::AgentStore::open(tmp.path().join("agents"))
        .expect("cold agent store")
        .snapshot_agent_events_for_test(durable.as_str())
        .expect("durable agent journal");
    let durable_append_ids = durable_journal
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPassiveContextAppended(appended) => Some(appended.operation_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(durable_append_ids, [control.operation_id.as_str()]);
}

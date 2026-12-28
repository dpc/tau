use super::*;

/// Catch-up records lifecycle generations without starting discovery. The
/// successful boundary starts one round, and subsequent live changes refresh
/// it.
#[test]
fn shell_discovery_starts_at_the_chat_replay_boundary() {
    use tau_shell_interaction::{Client, Operation, Reply, Response, Target, reply_message};

    let session_id: SessionId = "s1".parse().expect("session");
    let mut client = Client::new(session_id.clone());
    let mut pending = Some(&session_id);
    let name: tau_proto::ExtensionName = "remote".parse().expect("extension");
    let generation = tau_proto::ExtensionInstanceId::new(2);
    let publisher = tau_proto::EventPublisher::Harness;
    let ready = |name| {
        Event::ExtensionReady(tau_proto::ExtensionReady {
            extension_name: name,
            instance_id: generation,
            pid: None,
        })
    };
    for extension in ["remote", "other"] {
        let update = observe_shell_delivery(
            &mut client,
            &mut pending,
            &ready(extension.parse().expect("extension")),
            Some(&publisher),
            true,
        );
        assert!(update.requests.is_empty());
    }

    let boundary = |session, error| {
        Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
            session_id: session,
            main_agent_id: None,
            error,
        })
    };
    let complete = boundary(session_id.clone(), None);
    let wrong_session = boundary("s2".parse().expect("other session"), None);
    let failed = boundary(session_id.clone(), Some("history failed".to_owned()));
    for (event, replay) in [(&wrong_session, false), (&failed, false), (&complete, true)] {
        let update = observe_shell_delivery(&mut client, &mut pending, event, None, replay);
        assert!(update.requests.is_empty());
    }
    let update = observe_shell_delivery(&mut client, &mut pending, &complete, None, false);
    let [discovery] = update.requests.as_slice() else {
        panic!("expected exactly one initial discovery");
    };
    assert!(matches!(discovery.operation, Operation::Discover));
    let duplicate = observe_shell_delivery(&mut client, &mut pending, &complete, None, false);
    assert!(duplicate.requests.is_empty());

    let HarnessInputMessage::Emit(emit) = reply_message(&Reply {
        context: discovery.context.clone(),
        target: Target {
            instance: name.clone(),
            nonce: tau_shell_interaction::nonce(),
        },
        response: Response::Available {
            execute: true,
            complete: true,
        },
    }) else {
        unreachable!()
    };
    let mut advertisement = |instance_id| {
        observe_shell_delivery(
            &mut client,
            &mut pending,
            &emit.event,
            Some(&tau_proto::EventPublisher::Extension {
                name: name.clone(),
                instance_id,
                connection_id: "shell".parse().expect("connection"),
            }),
            false,
        )
    };
    assert!(
        advertisement(tau_proto::ExtensionInstanceId::new(1))
            .changed_endpoint
            .is_none(),
        "catch-up must retain lifecycle generation"
    );
    assert_eq!(
        advertisement(generation).changed_endpoint,
        Some(name.clone())
    );
    let exited = Event::ExtensionExited(tau_proto::ExtensionExited {
        instance_id: generation,
        extension_name: name.clone(),
        pid: None,
        exit_code: Some(0),
        signal: None,
    });
    observe_shell_delivery(&mut client, &mut pending, &exited, Some(&publisher), false);
    assert_eq!(client.endpoints().count(), 0);
    let late_publisher = tau_proto::EventPublisher::Extension {
        name: name.clone(),
        instance_id: generation,
        connection_id: "shell".parse().expect("connection"),
    };
    observe_shell_delivery(
        &mut client,
        &mut pending,
        &emit.event,
        Some(&late_publisher),
        false,
    );
    assert_eq!(
        client.endpoints().count(),
        0,
        "late reply cannot restore an exited shell"
    );
    let update = observe_shell_delivery(
        &mut client,
        &mut pending,
        &ready("new-shell".parse().expect("extension")),
        Some(&publisher),
        false,
    );
    assert!(
        matches!(update.requests.as_slice(), [request] if matches!(request.operation, Operation::Discover))
    );
}

/// The shared interactive-UI event wrapper keeps draft and focus observations
/// durable-by-default on the wire despite their transient event defaults.
#[test]
fn durable_emit_message_uses_false_metadata_for_liveness_events() {
    for event in [
        Event::UiPromptDraft(UiPromptDraft {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            target_agent_id: None,
            text: Some("typing".to_owned()),
        }),
        Event::UiFocusChanged(UiFocusChanged {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            focused: true,
        }),
    ] {
        assert!(!event.defaults_to_persist());
        let HarnessInputMessage::Emit(emit) = durable_emit_message(&event) else {
            panic!("UI event must use Emit");
        };
        assert!(emit.persist);
        assert_eq!(emit.event.as_ref(), &event);
    }
}

/// One-shot prompt submission must transfer the prompt allocation into the Emit
/// frame rather than copying prompt-sized bytes before protocol encoding.
#[test]
fn owned_durable_emit_message_preserves_prompt_allocation_identity() {
    let text = "large prompt sentinel ".repeat(4_096);
    let text_pointer = text.as_ptr();
    let event = Event::UiPromptSubmitted(UiPromptSubmitted {
        response_schema: None,
        delivery_delay: None,
        session_id: "s1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        text,
        agent_id: "agent"
            .parse::<tau_proto::AgentId>()
            .expect("known-safe AgentId must be valid"),
        literal: false,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
    });

    let HarnessInputMessage::Emit(emit) = durable_emit_message_owned(event) else {
        panic!("UI event must use Emit");
    };
    let Event::UiPromptSubmitted(submitted) = emit.event.as_ref() else {
        panic!("Emit must retain the submitted-prompt event");
    };

    assert_eq!(submitted.text.as_ptr(), text_pointer);
    assert!(emit.persist);
}

/// Moving a one-shot event must change only ownership: its encoded CBOR remains
/// byte-for-byte identical to the previous borrowed-event wrapper.
#[test]
fn owned_and_borrowed_durable_emit_messages_encode_identically() {
    let event = Event::UiPromptSubmitted(UiPromptSubmitted {
        response_schema: None,
        delivery_delay: None,
        session_id: "s1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        text: "literal prompt".to_owned(),
        agent_id: "agent"
            .parse::<tau_proto::AgentId>()
            .expect("known-safe AgentId must be valid"),
        literal: true,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
    });
    let borrowed = durable_emit_message(&event);
    let owned = durable_emit_message_owned(event);

    assert_eq!(
        tau_proto::encode_harness_input_to_vec(&owned).expect("encode owned message"),
        tau_proto::encode_harness_input_to_vec(&borrowed).expect("encode borrowed message")
    );
}

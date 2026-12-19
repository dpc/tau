/// Out-of-tree extensions can check registration examples with only their SDK
/// dependency.
#[test]
fn packaged_proto_validates_tool_examples() {
    use tau_proto::{
        ToolExample, ToolName, ToolSpec, ToolType, json_to_cbor, validate_tool_examples,
    };
    let mut tool = ToolSpec {
        exec_signature: None,
        name: ToolName::new("consumer"),
        model_visible_name: None,
        description: None,
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({"type": "string"})),
        format: None,
        enabled_by_default: true,
        tags: Vec::new(),
        background_support: None,
        provider_scope: None,
        cancellable: false,
        examples: vec![ToolExample {
            id: "valid".to_owned(),
            title: None,
            arguments: json_to_cbor(&serde_json::json!("example")),
            note: None,
            subcommand: None,
        }],
    };
    validate_tool_examples(&tool).expect("valid example");
    tool.examples[0].arguments = json_to_cbor(&serde_json::json!(1));
    let error = validate_tool_examples(&tool).expect_err("wrong argument type");
    assert!(error.to_string().contains("expected string"));
}

/// Checks the standalone template archive and its callback context on the SDK
/// MSRV.
#[test]
fn packaged_templates_share_strict_rendering_and_identity_helpers() {
    let mut renderer = tau_template::renderer();
    tau_template::register_stable_alphanumeric(&mut renderer, |len, context| {
        Ok(context.data()["owner"].as_str().expect("owner").repeat(len))
    });
    tau_template::register_random_alphanumeric(&mut renderer, |len, _| Ok("X".repeat(len)));
    let context = serde_json::json!({"owner": "a", "role": "<role>"});
    assert_eq!(
        renderer
            .render_template(
                "{{role}}-{{stable_alphanumeric 4}}-{{random_alphanumeric}}",
                &context
            )
            .unwrap(),
        "<role>-aaaa-XXXXXX"
    );
    assert!(renderer.render_template("{{missing}}", &context).is_err());
    assert!(
        renderer
            .render_template("{{stable_alphanumeric 0}}", &context)
            .is_err()
    );
}

/// Archives capture the caller package version without borrowing SDK
/// provenance.
#[test]
fn packaged_sdk_captures_consumer_build_identity() {
    let identity = tau_client::package_build_identity!();
    assert_eq!(identity.release, env!("CARGO_PKG_VERSION"));
    assert_eq!(identity.revision, None);
    let mut builder =
        tau_client::ExtensionBuilder::<()>::new("consumer", tau_proto::ClientKind::Tool)
            .expect("builder");
    builder.build_identity(identity);
}

/// Verifies that the packaged protocol and client surfaces resolve together.
#[test]
fn packaged_sdk_round_trips_the_advertised_protocol_version() {
    let encoded = tau_proto::encode_message_to_vec(&tau_proto::PROTOCOL_VERSION)
        .expect("protocol version should encode");
    let decoded: tau_proto::ProtocolVersion =
        tau_proto::decode_message_from_slice(&encoded).expect("protocol version should decode");

    assert_eq!(decoded, tau_proto::ProtocolVersion::new(30, 0));
    assert!(decoded.supports_directional_peers());
    assert!(!tau_proto::ProtocolVersion::new(29, 65).supports_directional_peers());
    assert!(tau_proto::socket::capabilities_supported(Some(decoded)));
    assert!(tau_proto::skill_catalog::supported_by(Some(decoded)));
    assert!(decoded.supports_direct_message_backing());
    assert!(!tau_proto::ProtocolVersion::new(29, 55).supports_direct_message_backing());
    assert!(decoded.supports_sender_resources());
    assert!(!tau_proto::ProtocolVersion::new(29, 28).supports_sender_resources());
    assert!(decoded.supports_route_requests());
    assert!(!tau_proto::ProtocolVersion::new(29, 23).supports_route_requests());
    assert!(decoded.supports_connected_messages());
    assert!(tau_proto::ProtocolVersion::new(29, 17).supports_peer_consent());
    assert!(!tau_proto::ProtocolVersion::new(29, 17).supports_connected_messages());
    assert!(decoded.supports_directed_message_facts());
    assert!(!tau_proto::ProtocolVersion::new(29, 15).supports_directed_message_facts());
    assert!(decoded.supports_native_reconciliation());
    assert!(!tau_proto::ProtocolVersion::new(29, 14).supports_native_reconciliation());
    assert!(decoded.supports_private_action_results());
    assert!(!tau_proto::ProtocolVersion::new(29, 11).supports_private_action_results());
    let _logging_initializer: fn(&'static str) = tau_client::init_logging_for;
}

/// A standalone bridge can gate and stamp a bodyless move on its original
/// reference.
#[test]
fn packaged_sdk_reports_a_message_move() {
    use tau_proto::{
        Event, MessageAgentTarget, MessageFactId, MessageFactRef, MessageMoved, MessagePublisherId,
        ProtocolVersion, RawMessagePublisherId,
    };
    assert!(tau_proto::PROTOCOL_VERSION.supports_message_moves());
    assert!(!ProtocolVersion::new(29, 9).supports_message_moves());
    let publisher = RawMessagePublisherId::new("bridge");
    let target = MessageFactRef {
        publisher_extension_id: publisher.clone(),
        message_id: MessageFactId::new("post"),
    };
    let reported = Event::MessageMovedReported(MessageMoved::new(
        publisher,
        MessageAgentTarget::new("agent"),
        target.clone(),
        None,
        Some("new topic".into()),
    ));
    let Some(Event::MessageMoved(fact)) =
        reported.into_stamped_canonical_message_fact(MessagePublisherId::parse("bridge").unwrap())
    else {
        panic!("move should be stamped")
    };
    assert_eq!(fact.target, target);
    assert_eq!(fact.destination.as_deref(), Some("new topic"));
}

/// A standalone producer can hash chunks with the same identity as its upload.
#[test]
fn packaged_sdk_streams_a_canonical_blob_key() {
    use tau_proto::{BlobDescriptor, BlobHasher, BlobIdentity, BlobOp, BlobValue};

    let mut hasher = BlobHasher::begin(Some("é.txt"), Some("text/plain")).expect("metadata");
    hasher.update(b"pay");
    hasher.update(b"load");
    let key = hasher.finish();
    assert_eq!(key.as_str(), "86484fd11ba2885c1721ec45");

    let mut upload = tau_client::BlobUpload::with_metadata(
        b"payload".to_vec(),
        Some("é.txt".into()),
        Some("text/plain".into()),
    )
    .expect("upload");
    let Some(BlobOp::Begin { identity, .. }) = upload.next_op() else {
        panic!("initial upload operation");
    };
    assert!(matches!(identity, BlobIdentity::MetadataV2 { .. }));
    let descriptor = BlobDescriptor::from_bytes(b"payload", identity).expect("descriptor");
    assert_eq!(descriptor.key, key);
    upload
        .accept(BlobValue::Upload {
            upload: "fixture-upload".parse().expect("upload id"),
        })
        .expect("begin response");
    upload
        .accept(BlobValue::Written { next_offset: 7 })
        .expect("write response");
    upload
        .accept(BlobValue::Descriptor(descriptor))
        .expect("verify final descriptor");
    assert_eq!(upload.descriptor().expect("completed upload").key, key);
}

/// An observer can distinguish fresh, recovered, and unknown prompt triggers.
#[test]
fn packaged_sdk_round_trips_prompt_trigger_freshness() {
    use tau_proto::{
        AgentPromptStarted, Event, EventDelivery, PromptOperation, PromptOriginator, UnixMicros,
        decode_message_from_slice, encode_message_to_vec,
    };

    let event = Event::AgentPromptStarted(AgentPromptStarted {
        compaction_recall_blob: None,
        agent_prompt_id: "prompt".parse().expect("prompt"),
        agent_id: "agent".parse().expect("agent"),
        session_id: "session".parse().expect("session"),
        model: "test/model".parse().expect("model"),
        model_params: None,
        outer_turn_id: None,
        operation: PromptOperation::Inference,
        originator: PromptOriginator::User,
        ctx_id: None,
    });
    for freshness in [Some(true), Some(false), None] {
        let mut delivery = EventDelivery::live(UnixMicros::new(1), event.clone());
        delivery.prompt_trigger_fresh = freshness;
        let encoded = encode_message_to_vec(&delivery).expect("prompt delivery encodes");
        let decoded: EventDelivery =
            decode_message_from_slice(&encoded).expect("prompt delivery decodes");
        assert_eq!(decoded, delivery);
    }
}

/// A standalone publisher can send a preview separately from the agent body.
#[test]
fn packaged_sdk_round_trips_a_delivery_preview() {
    use tau_proto::{
        Event, MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty,
        RawMessagePublisherId, decode_message_from_slice, encode_message_to_vec,
    };

    let mut report = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "<notification>Agent context</notification>",
    );
    report.display_text = Some("A new notification".to_owned());
    let encoded =
        encode_message_to_vec(&Event::MessageDeliveredReported(report)).expect("encode report");
    let Event::MessageDeliveredReported(decoded) =
        decode_message_from_slice(&encoded).expect("decode report")
    else {
        panic!("expected a delivery report");
    };
    assert_eq!(decoded.transcript_text(), "A new notification");
    assert_eq!(decoded.text, "<notification>Agent context</notification>");
}

/// A standalone notifier can subscribe to and decode the typed live request.
#[test]
fn packaged_sdk_exposes_live_attention_requests() {
    use tau_proto::{
        AgentAttentionRequested, Event, EventName, HarnessOutputMessage, UnixMicros,
        decode_message_from_slice, encode_message_to_vec,
    };

    let request = AgentAttentionRequested {
        session_id: "build".parse().expect("session"),
        agent_id: "worker".parse().expect("agent"),
        reason: "Approve the migration?".into(),
    };
    let delivery = HarnessOutputMessage::deliver_live(
        UnixMicros::new(1),
        Event::AgentAttentionRequested(request.clone()),
    );
    let bytes = encode_message_to_vec(&delivery).expect("encode request delivery");
    let decoded: HarnessOutputMessage =
        decode_message_from_slice(&bytes).expect("decode request delivery");
    let delivery = decoded.as_delivery().expect("event delivery");
    assert!(!delivery.replay);
    assert_eq!(delivery.event.name(), EventName::AGENT_ATTENTION_REQUESTED);
    assert_eq!(
        delivery.event.name().to_string(),
        "agent.attention_requested"
    );
    assert_eq!(*delivery.event, Event::AgentAttentionRequested(request));
}

/// Registry consumers retain explicit cancellation capability, schedule
/// updates, and actual cancellation terminals rather than treating scheduling
/// as completion.
#[test]
fn packaged_sdk_exposes_cooperative_cancellation() {
    use tau_proto::*;
    let spec = ToolSpec {
        exec_signature: None,
        name: ToolName::new("consumer"),
        cancellable: true,
        provider_scope: None,
        model_visible_name: None,
        description: None,
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: vec![],
        enabled_by_default: true,
        background_support: None,
        examples: vec![],
    };
    let bytes = encode_message_to_vec(&spec).expect("encode capability");
    assert_eq!(
        decode_message_from_slice::<ToolSpec>(&bytes).expect("decode capability"),
        spec
    );
    let mut missing_capability = serde_json::to_value(&spec).expect("declaration");
    missing_capability
        .as_object_mut()
        .expect("object")
        .remove("cancellable");
    assert!(serde_json::from_value::<ToolSpec>(missing_capability).is_err());

    let call_id = ToolCallId::new("call");
    let scheduled = Event::ToolCancellationScheduled(ToolCancellationScheduled {
        target_call_id: call_id.clone(),
        revision: 2,
        timeout: 10,
    });
    let bytes = encode_message_to_vec(&scheduled).expect("encode schedule");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode schedule"),
        scheduled
    );
    assert!(tau_client::ToolTerminalOutcome::try_from(scheduled).is_err());

    let cancelled = ToolCancelled {
        output: Some("last output".into()),
        captured_output: None,
        call_id,
        tool_name: spec.name,
        tool_type: ToolType::Function,
        presentation: ToolResultPresentation::default(),
        display: None,
    };
    let reported =
        tau_client::ToolTerminalOutcome::Cancelled(cancelled.clone()).into_reported_event();
    assert_eq!(reported, Event::ToolCancelledReported(cancelled));
    let bytes = encode_message_to_vec(&reported).expect("encode cancellation");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode cancellation"),
        reported
    );
}

/// Published consumers can supply a native before snapshot without replacing
/// the canonical full replacement text or changing ordinary report transport.
#[test]
fn packaged_sdk_exposes_native_edit_snapshots() {
    use tau_proto::*;
    let mut edit = MessageEdited::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("bridge"),
            message_id: MessageFactId::new("post"),
        },
        None,
        None,
        "full replacement",
    );
    edit.previous_text = Some("native before".into());
    let input = HarnessInputMessage::emit(Event::MessageEditedReported(edit));
    let encoded = encode_message_to_vec(&input).expect("encode");
    let HarnessInputMessage::Emit(decoded) =
        decode_harness_input_from_slice(&encoded).expect("decode")
    else {
        panic!("emit");
    };
    let Event::MessageEditedReported(edit) = *decoded.event else {
        panic!("edit report");
    };
    assert_eq!(edit.text, "full replacement");
    assert_eq!(edit.previous_text.as_deref(), Some("native before"));
    let publisher = MessagePublisherId::parse("bridge").expect("publisher");
    let mut equal = edit.with_publisher(publisher);
    equal.previous_text = Some(equal.text.clone());
    let projection = project_message_fact(&Event::MessageEdited(equal))
        .expect("message fact")
        .expect("valid suppression");
    assert!(projection.item.is_none());
    assert!(!projection.activates_model);
}

/// External consumers can submit canonical acceptance requests and distinguish
/// accepted duplicates, definite rejection, and uncertain completion.
#[test]
fn packaged_sdk_exposes_canonical_message_acceptance() {
    use tau_proto::*;
    let _new: fn(tau_client::ClientHandle) -> tau_client::MessageAcceptanceClient =
        tau_client::MessageAcceptanceClient::new;
    let _start: fn(
        &tau_client::MessageAcceptanceClient,
        SessionId,
        MessageDelivered<RawMessagePublisherId>,
        Option<ProtocolVersion>,
    ) -> Result<String, tau_client::ClientError> =
        tau_client::MessageAcceptanceClient::start_request;
    let _existing: fn(
        &tau_client::MessageAcceptanceClient,
        SessionId,
        MessageDelivered<RawMessagePublisherId>,
        Option<ProtocolVersion>,
    ) -> Result<String, tau_client::ClientError> =
        tau_client::MessageAcceptanceClient::start_existing_request;
    let report = MessageDelivered::new(
        RawMessagePublisherId::new("consumer"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    assert!(!report.idempotent_acceptance);
    let request =
        HarnessInputMessage::MessageAcceptanceRequest(Box::new(MessageAcceptanceRequest {
            request_id: "attempt".into(),
            session_id: "session".parse().expect("session"),
            mode: MessageAcceptanceMode::ExistingOnly,
            report,
        }));
    let bytes = encode_message_to_vec(&request).expect("encode acceptance");
    assert_eq!(
        decode_message_from_slice::<HarnessInputMessage>(&bytes).expect("decode acceptance"),
        request
    );
    for outcome in [
        MessageAcceptanceOutcome::Accepted { duplicate: false },
        MessageAcceptanceOutcome::Accepted { duplicate: true },
        MessageAcceptanceOutcome::Rejected {
            reason: "refused".into(),
        },
        MessageAcceptanceOutcome::Unknown {
            reason: "uncertain".into(),
        },
    ] {
        let result = HarnessOutputMessage::MessageAcceptanceResult(MessageAcceptanceResult {
            witness: None,
            request_id: "attempt".into(),
            outcome,
        });
        let bytes = encode_message_to_vec(&result).expect("encode outcome");
        assert_eq!(
            decode_message_from_slice::<HarnessOutputMessage>(&bytes).expect("decode outcome"),
            result
        );
    }
}

/// Registry consumers must retain display and notice snapshots and gate both
/// acceptance modes before transport, preserving plain requests to protocol
/// 23.2.
#[test]
fn packaged_sdk_gates_incoming_notices_on_the_wire() {
    use std::io::{Cursor, Write};
    use std::sync::{Arc, Mutex};

    use tau_client::{ExtensionBuilder, MessageAcceptanceClient, TauExtension, TauExtensionRunner};
    use tau_proto::*;

    /// Minimal external extension exercising the public runtime startup path.
    struct Consumer;
    impl TauExtension for Consumer {
        type State = ();
        fn name(&self) -> &'static str {
            "consumer"
        }
        fn register(self, builder: &mut ExtensionBuilder<()>) {
            builder.subscribe_empty();
        }
    }

    /// Captures real framed output until runtime finish flushes the writer.
    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("output lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for minor in [2, 3, 4] {
        let version = ProtocolVersion::new(23, minor);
        let mut input = Vec::new();
        HarnessOutputWriter::new(&mut input)
            .write_message(&HarnessOutputMessage::Configure(Configure {
                purpose: ConfigurePurpose::Runtime,
                blob_limits: Default::default(),
                harness_protocol_version: Some(version),
                tool_prefix: None,
                config: CborValue::Null,
                instance_name: "consumer".parse().expect("instance name"),
                state_dir: None,
                secrets: Default::default(),
                absent_optional_secrets: Default::default(),
                settings_files: Default::default(),
            }))
            .expect("configure");
        let output = Output::default();
        let runtime = TauExtensionRunner::new(Consumer)
            .start_manual_loop(Cursor::new(input), output.clone(), ())
            .expect("runtime");
        let client = MessageAcceptanceClient::new(runtime.handle());
        let mut expected = Vec::new();
        for (noticed, connection) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut report = MessageDelivered::new(
                RawMessagePublisherId::new("consumer"),
                MessageAgentTarget::new("agent"),
                MessageFactId::new("message"),
                MessageParty {
                    stable_id: "sender".into(),
                    display_name: None,
                    sender_auth: None,
                    sender_trust: None,
                },
                None,
                "body",
            );
            assert!(report.incoming_notice.is_none());
            assert!(report.connection_id.is_none());
            if connection {
                report.connection_id = std::num::NonZeroU64::new(7);
            }
            if noticed {
                let notice = MessageIncomingNotice::new("endpoint".into(), "local guidance".into())
                    .expect("validated notice");
                assert_eq!(notice.scope(), "endpoint");
                assert_eq!(notice.text(), "local guidance");
                report.incoming_notice = Some(notice);
            }
            for mode in [
                MessageAcceptanceMode::AcceptNew,
                MessageAcceptanceMode::ExistingOnly,
            ] {
                let session = "session".parse().expect("session");
                let result = match mode {
                    MessageAcceptanceMode::AcceptNew => {
                        client.start_request(session, report.clone(), Some(version))
                    }
                    MessageAcceptanceMode::ExistingOnly => {
                        client.start_existing_request(session, report.clone(), Some(version))
                    }
                };
                if (noticed && minor < 3) || (connection && minor < 4) {
                    assert!(
                        result.is_err(),
                        "older hosts must reject unsupported metadata"
                    );
                } else {
                    expected.push((result.expect("supported request"), mode, report.clone()));
                }
            }
        }
        runtime.finish().expect("flush runtime");
        let mut reader =
            HarnessInputReader::new(Cursor::new(output.0.lock().expect("output lock").clone()));
        let mut actual = Vec::new();
        while let Some(message) = reader.read_message().expect("decode output") {
            if let HarnessInputMessage::MessageAcceptanceRequest(request) = message {
                actual.push((request.request_id, request.mode, request.report));
            }
        }
        assert_eq!(actual, expected, "unsupported requests must emit no frames");
    }
}

/// Packaged tool input accepts copied references without widening stored
/// identities.
#[test]
fn packaged_sdk_normalizes_blob_tool_inputs() {
    use tau_proto::*;
    let key = BlobKey::parse("0123456789abcdef01234567").expect("key");
    for text in [key.to_string(), blob_uri(&key), blob_reference(&key)] {
        let input: BlobReference = CborValue::Text(text).deserialized().expect("tool input");
        assert_eq!(input.key(), &key);
        let encoded = encode_message_to_vec(&input).expect("encode bare identity");
        let decoded: BlobKey = decode_message_from_slice(&encoded).expect("strict identity");
        assert_eq!(decoded, key);
    }
}

/// Registry consumers preserve metadata-bound uploads and verify downloaded
/// bytes.
#[test]
fn packaged_sdk_preserves_blob_identity() {
    use tau_proto::*;
    let identity = BlobIdentity::metadata(Some("output.txt".into()), Some("text/plain".into()))
        .expect("metadata");
    let descriptor = BlobDescriptor::from_bytes(b"output", identity.clone()).expect("descriptor");
    let begin = BlobOp::Begin {
        size: descriptor.size,
        identity,
    };
    let bytes = encode_message_to_vec(&(begin.clone(), descriptor.clone())).expect("encode");
    let decoded: (BlobOp, BlobDescriptor) = decode_message_from_slice(&bytes).expect("decode");
    assert_eq!(decoded, (begin, descriptor));
    decoded
        .1
        .verify(b"output")
        .expect("complete identity verifies");
    assert!(decoded.1.verify(b"changed").is_err());
}

/// Protocol 23 peers decode native foreground output and updated discovery
/// facts.
#[test]
fn packaged_sdk_preserves_native_output_and_discovery_updates() {
    use tau_proto::*;
    let presentation = ToolResultPresentation::NativeCapturedOutput;
    let delivery = DiscoveryContextDelivery {
        notice_only: false,
        workdirs: vec![],
        scope: vec![],
        items: vec![],
        updated: vec!["skill:example".into()],
        instruction_diffs: None,
    };
    let bytes = encode_message_to_vec(&(presentation.clone(), delivery.clone())).expect("encode");
    let decoded: (ToolResultPresentation, DiscoveryContextDelivery) =
        decode_message_from_slice(&bytes).expect("decode");
    assert_eq!(decoded, (presentation, delivery));
}

/// Packaged bridge consumers can opt in without changing ordinary defaults.
#[test]
fn packaged_sdk_preserves_canonical_main_receiver_target() {
    use tau_proto::*;
    let mut config = tau_client::BridgeReceiverConfig::default();
    assert_eq!(config.target, BridgeReceiverTarget::Ordinary);
    config.target = BridgeReceiverTarget::CanonicalMain;
    config.register_on_start = true;
    let request = BridgeReceiverRequest {
        request_id: "main".to_owned(),
        session_id: SessionId::parse("session").expect("session"),
        role: None,
        target: config.target,
        mode: config.resolution_mode(None, true),
    };
    assert!(matches!(request.mode, BridgeReceiverMode::Ensure { .. }));
    let encoded = encode_message_to_vec(&request).expect("encode");
    assert_eq!(
        decode_message_from_slice::<BridgeReceiverRequest>(&encoded).expect("decode"),
        request
    );
}

/// Registry consumers can preserve typed passive discovery receipts and
/// previews.
#[test]
fn packaged_sdk_preserves_discovery_context() {
    use tau_proto::*;
    let item = DiscoveryContextItem {
        identity: "skill:example".into(),
        version: "example-version".into(),
        authority: ContextAuthority::ToolData,
        content: "Example skill advertisement".into(),
        applies_to: None,
    };
    let delivery = DiscoveryContextDelivery {
        notice_only: false,
        workdirs: vec![],
        scope: vec![item.reference()],
        items: vec![item],
        updated: vec![],
        instruction_diffs: None,
    };
    let event = Event::AgentUserMessageInjected(AgentUserMessageInjected {
        agent_id: "worker".parse().expect("agent"),
        discovery_context: Some(delivery.clone()),
        inference_activation: false,
        text: String::new(),
        message_class: PromptMessageClass::default(),
    });
    let bytes = encode_message_to_vec(&event).expect("encode discovery receipt");
    let decoded: Event = decode_message_from_slice(&bytes).expect("decode discovery receipt");
    assert_eq!(decoded, event);
    let preview = RenderedPromptResult {
        request_id: "preview".into(),
        prompt: Some("Example system prompt".into()),
        error: None,
        discovery_context: Some(delivery),
    };
    let bytes = encode_message_to_vec(&preview).expect("encode discovery preview");
    let decoded: RenderedPromptResult =
        decode_message_from_slice(&bytes).expect("decode discovery preview");
    assert_eq!(decoded, preview);
}

/// Registry consumers retain message links, native mentions, and adjacent reply
/// quotes on delivered and edited reports without adding another delivery.
#[test]
fn packaged_sdk_preserves_native_message_context() {
    use tau_proto::*;
    let publisher = RawMessagePublisherId::new("bridge");
    let target = MessageFactRef {
        publisher_extension_id: publisher.clone(),
        message_id: MessageFactId::new("parent"),
    };
    let evidence = MessageMentionEvidence {
        mentions_self: Some(false),
        people: Vec::new(),
    };
    let links = MessageLinks {
        root_id: Some(MessageFactId::new("root")),
        previous_id: Some(MessageFactId::new("previous")),
        reply_to_id: Some(MessageFactId::new("parent")),
    };
    let reply = MessageReplyContext {
        relation: MessageReplyRelation::Reply,
        reference: Some(MessageReplyReference::Canonical(target.clone())),
        author: None,
        text: Some("Parent text\nwith a literal </quoted_message> close".into()),
        excerpt: false,
    };
    let mut delivered = MessageDelivered::new(
        publisher.clone(),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("delivery"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "Outer request",
    );
    assert_eq!(delivered.mention_evidence, None);
    assert_eq!(delivered.reply_context, None);
    assert_eq!(delivered.links, None);
    delivered.links = Some(links.clone());
    delivered.mention_evidence = Some(evidence.clone());
    delivered.reply_context = Some(reply.clone());
    let mut edited = MessageEdited::new(
        publisher,
        MessageAgentTarget::new("agent"),
        target,
        None,
        None,
        "Edited request",
    );
    assert_eq!(edited.mention_evidence, None);
    assert_eq!(edited.reply_context, None);
    assert_eq!(edited.links, None);
    edited.links = Some(links);
    edited.mention_evidence = Some(evidence);
    edited.reply_context = Some(reply);
    for event in [
        Event::MessageDeliveredReported(delivered),
        Event::MessageEditedReported(edited),
    ] {
        let bytes = encode_message_to_vec(&event).expect("encode native context");
        let decoded: Event = decode_message_from_slice(&bytes).expect("decode native context");
        assert_eq!(decoded, event);
        let publisher = MessagePublisherId::parse("bridge").expect("canonical publisher");
        let canonical = match decoded {
            Event::MessageDeliveredReported(fact) => {
                Event::MessageDelivered(fact.with_publisher(publisher))
            }
            Event::MessageEditedReported(fact) => {
                Event::MessageEdited(fact.with_publisher(publisher))
            }
            _ => panic!("expected incoming report"),
        };
        let projection = project_message_fact(&canonical)
            .expect("message")
            .expect("projection");
        assert!(projection.activates_model);
        assert_eq!(
            projection
                .item
                .as_ref()
                .expect("visible item")
                .content
                .len(),
            2
        );
        let ContentPart::Text { text } =
            &projection.item.as_ref().expect("visible item").content[0]
        else {
            panic!("message text part");
        };
        assert!(text.contains("root_id=\"root\" previous_id=\"previous\" reply_to_id=\"parent\""));
        let ContentPart::Text { text } =
            &projection.item.as_ref().expect("visible item").content[1]
        else {
            panic!("quote text part");
        };
        assert!(QUOTED_MESSAGE_PAYLOAD_ENVELOPE.matches_whole(text));
        assert!(text.contains("Parent text\nwith a literal &lt;/quoted_message&gt; close"));
    }
}

/// Sent-message links survive the packaged wire API without activating a model.
#[test]
fn packaged_sdk_preserves_sent_message_links() {
    use tau_proto::*;
    let mut report = MessageSent::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("sent"),
        None,
        None,
        "Reply",
    );
    assert_eq!(report.links, None);
    report.links = Some(MessageLinks {
        root_id: Some(MessageFactId::new("root")),
        ..Default::default()
    });
    let event = Event::MessageSentReported(report);
    let bytes = encode_message_to_vec(&event).expect("encode sent links");
    let decoded: Event = decode_message_from_slice(&bytes).expect("decode sent links");
    assert_eq!(decoded, event);
    let canonical = decoded
        .into_stamped_canonical_message_fact(
            MessagePublisherId::parse("bridge").expect("publisher"),
        )
        .expect("stamp");
    let projection = project_message_fact(&canonical)
        .expect("message")
        .expect("projection");
    assert!(!projection.activates_model);
    let ContentPart::Text { text } = &projection.item.as_ref().expect("visible item").content[0]
    else {
        panic!("message text part");
    };
    assert!(text.contains("message_ref=\"sent\" root_id=\"root\""));
}

/// Notification hints survive the packaged wire API without losing delivery
/// identity.
#[test]
fn packaged_sdk_preserves_notification_presentation() {
    use tau_proto::*;
    let mut report = MessageDelivered::new(
        RawMessagePublisherId::new("notices"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("delivery-id"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "New activity.\nhttps://example.com/issue/1",
    );
    assert_eq!(report.presentation, None);
    report.presentation = Some(MessagePresentation::Notification);
    let event = Event::MessageDeliveredReported(report);
    let bytes = encode_message_to_vec(&event).expect("encode notification");
    let decoded: Event = decode_message_from_slice(&bytes).expect("decode notification");
    assert_eq!(decoded, event);
}

/// Consumers must distinguish review acceptance from worker delivery and retain
/// the durable review reference when main releases the original message.
#[test]
fn packaged_sdk_preserves_peer_review_routing() {
    use tau_proto::*;
    let main: AgentId = "main".parse().expect("main");
    let worker: AgentId = "worker".parse().expect("worker");
    let ack = ExternalAgentMessageResult {
        request_id: "request".into(),
        failure: None,
        recipient_id: Some(main.clone()),
        review_recipient: Some(worker.clone()),
        started: false,
    };
    let bytes = encode_message_to_vec(&ack).expect("encode ack");
    let decoded: ExternalAgentMessageResult =
        decode_message_from_slice(&bytes).expect("decode ack");
    assert_eq!(decoded.recipient_id, Some(main.clone()));
    assert_eq!(decoded.review_recipient, Some(worker.clone()));
    assert_ne!(decoded.recipient_id, decoded.review_recipient);
    let sent = Event::AgentMessageSent(AgentMessageSent {
        message_id: "message".parse().expect("message"),
        sender_id: "sender".parse().expect("sender"),
        recipient: AgentMessageRecipient::ExternalAgent {
            session_id: "session".parse().expect("session"),
            agent_id: main.clone(),
        },
        kind: AgentMessageKind::default(),
        sender_notice: None,
        peer_address: None,
        review_recipient: Some(worker.clone()),
        message: "review me".into(),
    });
    let bytes = encode_message_to_vec(&sent).expect("encode sent");
    let decoded: Event = decode_message_from_slice(&bytes).expect("decode sent");
    assert_eq!(decoded, sent);

    for review in [
        PeerMessageReview::Pending {
            intended_recipient: worker.clone(),
        },
        PeerMessageReview::Released {
            source: PeerMessageReviewReference {
                main_agent_id: main.clone(),
                durable_event_seq: 42,
            },
        },
    ] {
        let recipient_id = match &review {
            PeerMessageReview::Pending { .. } | PeerMessageReview::Outbound { .. } => main.clone(),
            PeerMessageReview::Released { .. } | PeerMessageReview::Notice { .. } => worker.clone(),
        };
        let received = Event::AgentMessageReceived(AgentMessageReceived {
            message_id: "message".parse().expect("message"),
            sender_id: "sender".parse().expect("sender"),
            sender_session_id: Some("sender-session".parse().expect("sender session")),
            cli_origin: None,
            recipient_id,
            kind: AgentMessageKind::default(),
            delivery_delay: None,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_review: Some(review),
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            message: "review me".into(),
        });
        let bytes = encode_message_to_vec(&received).expect("encode receive");
        let decoded: Event = decode_message_from_slice(&bytes).expect("decode receive");
        assert_eq!(decoded, received);
    }
}

/// Main ownership survives runtime unavailability; SDK consumers need the
/// distinct event, replay identity, UI request and protected-unload outcome.
#[test]
fn packaged_sdk_preserves_main_agent_lifecycle() {
    use tau_proto::*;
    let session_id: SessionId = "session".parse().expect("session");
    let agent_id: AgentId = "main".parse().expect("main");
    for event in [
        Event::SessionAgentLoaded(SessionAgentLoaded {
            main: true,
            session_id: session_id.clone(),
            agent_id: agent_id.clone(),
            agent_initialization_id: "initialization".parse().expect("initialization"),
            ephemeral: false,
        }),
        Event::AgentRuntimeUnavailable(AgentRuntimeUnavailable {
            session_id: session_id.clone(),
            agent_id: agent_id.clone(),
        }),
        Event::SessionReplayComplete(SessionReplayComplete {
            main_agent_id: Some(agent_id),
            session_id,
            error: None,
        }),
    ] {
        let bytes = encode_message_to_vec(&event).expect("encode main event");
        let decoded: Event = decode_message_from_slice(&bytes).expect("decode main event");
        assert_eq!(decoded, event);
    }
    let bytes =
        encode_message_to_vec(&HarnessInputMessage::UiEnsureMainAgent).expect("encode ensure");
    let decoded: HarnessInputMessage = decode_message_from_slice(&bytes).expect("decode ensure");
    assert!(matches!(decoded, HarnessInputMessage::UiEnsureMainAgent));
    let bytes =
        encode_message_to_vec(&UnloadSessionAgentOutcome::MainAgent).expect("encode outcome");
    let decoded: UnloadSessionAgentOutcome =
        decode_message_from_slice(&bytes).expect("decode outcome");
    assert_eq!(decoded, UnloadSessionAgentOutcome::MainAgent);
}

/// Consumers decode stable partial answer history and nonterminal response
/// ownership instead of treating every completed response as a finished turn.
#[test]
fn packaged_sdk_round_trips_explicit_response_continuation() {
    let phase = tau_proto::MessagePhase::PartialAnswer;
    let stop = tau_proto::ProviderStopReason::Continue;
    let bytes = tau_proto::encode_message_to_vec(&(phase, stop)).expect("encode");
    let decoded: (tau_proto::MessagePhase, tau_proto::ProviderStopReason) =
        tau_proto::decode_message_from_slice(&bytes).expect("decode");
    assert_eq!(decoded, (phase, stop));
    assert_eq!(phase.as_openai_wire(), "partial_answer");
    assert!(!stop.requests_tool_calls());
}

/// New consumers distinguish prepared references and default to inline output.
#[test]
fn packaged_sdk_round_trips_prepared_image_reference_and_invocation_policy() {
    let content = tau_proto::ToolResultContentPart::ImageReference(tau_proto::ImageReference {
        blob: tau_proto::BlobDescriptor::new(
            tau_proto::BlobKey::parse("ab".repeat(12)).expect("key"),
            3,
        )
        .expect("descriptor"),
        media_type: tau_proto::ImageMediaType::Png,
        width: 1,
        height: 1,
        detail: tau_proto::ImageDetail::High,
    });
    let encoded = tau_proto::encode_message_to_vec(&content).expect("encode reference");
    let decoded: tau_proto::ToolResultContentPart =
        tau_proto::decode_message_from_slice(&encoded).expect("decode reference");
    assert_eq!(decoded, content);
    assert!(decoded.is_media_reference());
    assert_eq!(decoded.encoded_media_bytes(), 3);
    let legacy = format!("blake3:{}", "ab".repeat(32));
    assert!(tau_proto::BlobKey::parse(&legacy).is_err());
    let encoded = tau_proto::encode_message_to_vec(&legacy).expect("encode legacy key");
    assert!(tau_proto::decode_message_from_slice::<tau_proto::BlobKey>(&encoded).is_err());
    let policy = tau_proto::ToolInvocationPolicy::default();
    assert_eq!(
        policy.prepared_image_storage,
        tau_proto::PreparedImageStorage::Inline
    );
}

/// Archive consumers retain exact declaration identity and bounded final
/// source, rather than confusing incremental reports with canonical updates or
/// receipts.
#[test]
fn packaged_sdk_preserves_streamed_output_and_completion() {
    use tau_proto::*;
    assert_eq!(TOOL_OUTPUT_STREAM_TAG, "tool:output-stream");
    let call_id = ToolCallId::new("call");
    let tool_name = ToolName::new("consumer");
    let call = ToolCallRef {
        declaration: ObservationId::from_bytes([7; 16]),
        item_index: 2,
    };
    let report = ToolOutputReport {
        call_id: call_id.clone(),
        tool_name: tool_name.clone(),
        sequence: 0,
        text: "first batch".into(),
        omitted_bytes: 17,
    };
    let update = ToolOutputUpdate {
        call,
        output: report.clone(),
    };
    let capture = ToolFinalOutput::capture(
        &CborValue::Text("final diagnostic".into()),
        ProviderToolResultStatus::Success,
    );
    assert_eq!(capture.text, "final diagnostic");
    assert_eq!(capture.omitted_bytes, 0);
    let terminal = ToolBackgroundError {
        outcome: ToolBackgroundErrorOutcome::Cancelled,
        restart_repair: false,
        captured_output: Some(capture),
        call_id: call_id.clone(),
        tool_name,
        tool_type: ToolType::Function,
        message: "cancelled".into(),
        details: None,
        display: None,
        originator: PromptOriginator::User,
    };
    for event in [
        Event::ToolOutputReported(report),
        Event::ToolOutputUpdated(update),
        Event::ToolResult(ToolResult {
            captured_output: terminal.captured_output.clone(),
            call_id: call_id.clone(),
            tool_name: terminal.tool_name.clone(),
            tool_type: ToolType::Function,
            result: CborValue::Null,
            presentation: ToolResultPresentation::ToolStreamReceipt,
            provider_content: vec![],
            kind: ToolResultKind::default(),
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolBackgroundError(terminal),
    ] {
        let bytes = encode_message_to_vec(&event).expect("encode output event");
        assert_eq!(
            decode_message_from_slice::<Event>(&bytes).expect("decode output event"),
            event
        );
    }
    for outcome in [
        ToolCompletionOutcome::Completed,
        ToolCompletionOutcome::Error,
        ToolCompletionOutcome::Cancelled,
    ] {
        let receipt = tool_completion_receipt(&call_id, outcome);
        assert_eq!(
            receipt,
            CborValue::Map(vec![
                (
                    CborValue::Text("cause".into()),
                    CborValue::Text("call".into())
                ),
                (
                    CborValue::Text("outcome".into()),
                    CborValue::Text(outcome.as_str().into())
                ),
            ])
        );
    }
}

/// Frozen item indices must survive packaging on the canonical declaration;
/// they are not inferred from a later registry or producer report.
#[test]
fn packaged_sdk_preserves_declaration_frozen_output_policy() {
    use tau_proto::*;
    let declaration = ProviderResponseFinished {
        accepted_trailer_text: Vec::new(),
        streamed_tool_items: vec![0],
        full_tool_call_displays: Vec::new(),
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        interrupted_retry: false,
        final_status_disposition: FinalStatusDisposition::Accepted,
        agent_prompt_id: "prompt".parse().expect("prompt"),
        agent_id: "agent".parse().expect("agent"),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: ToolCallId::new("call"),
            name: ToolName::new("consumer"),
            tool_type: ToolType::Function,
            arguments: CborValue::Null,
            raw_arguments_json: None,
            responses_envelope: None,
        })],
        stop_reason: ProviderStopReason::ToolCalls,
        error: None,
        failure_kind: None,
        error_category: None,
        context_limit_telemetry: None,
        recovery_disposition: ContextRecoveryDisposition::default(),
        output_length_disposition: OutputLengthDisposition::default(),
        provider_attempt: ProviderAttempt::default(),
        automatic_compaction_decision: None,
        originator: PromptOriginator::User,
        usage: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    };
    let event = Event::ProviderResponseFinished(declaration);
    let bytes = encode_message_to_vec(&event).expect("encode declaration");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode declaration"),
        event
    );
}

/// Consumers preserve measured zero separately from an unknown estimate.
#[test]
fn packaged_sdk_preserves_compaction_effectiveness() {
    use tau_proto::*;
    let effectiveness = CompactionEffectiveness {
        estimator: "consumer-estimator-v1".into(),
        prefix_before: Some(TokenCount::new(100)),
        total_before: Some(TokenCount::new(150)),
        replacement_after: Some(TokenCount::new(0)),
        total_after: None,
    };
    let event = Event::AgentCompacted(AgentCompacted {
        effectiveness: Some(effectiveness),
        compaction_input_bytes: None,
        agent_id: "agent".parse().expect("agent"),
        transaction_id: CompactionTransactionId::parse("transaction").expect("transaction"),
        cut: AgentHead::Root,
        suffix_end: AgentHead::Root,
        compact_prompt_id: "prompt".parse().expect("prompt"),
        model: "openai/consumer".parse().expect("model"),
        operation: PromptOperation::StandaloneCompaction,
        original_input_tokens: None,
        compaction_output_tokens: None,
        replacement_window: vec![],
    });
    let bytes = encode_message_to_vec(&event).expect("encode estimates");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode estimates"),
        event
    );
}

/// UI discovery DTOs and consumer-local MIME inference must survive packaging.
#[test]
fn packaged_sdk_exposes_clipboard_blob_helpers() {
    let op = tau_proto::BlobOp::List {
        prefix: String::new(),
        limit: 10,
    };
    let encoded = tau_proto::encode_message_to_vec(&op).expect("list encoding");
    let decoded: tau_proto::BlobOp =
        tau_proto::decode_message_from_slice(&encoded).expect("list decoding");
    assert_eq!(op, decoded);
    let media = tau_client::BlobMedia::select(b"\0binary", None).expect("media");
    assert_eq!(media.mime, "application/octet-stream");
    assert!(!media.plain_alias);
}

/// The source-only SDK bump must include generic publisher and passive append
/// surfaces, not just advertise the new revision.
#[test]
fn packaged_sdk_exposes_generic_passive_context() {
    let request = tau_proto::Event::ExtPassiveContextAppendRequest(
        tau_proto::ExtPassiveContextAppendRequest {
            kind: tau_proto::PassiveContextKind::UserCommandOutput,
            inference_activation: true,
            session_id: "session".parse().expect("session"),
            agent_id: "agent".parse().expect("agent"),
            operation_id: "operation".to_owned(),
            body: "output".to_owned(),
        },
    );
    let encoded = tau_proto::encode_message_to_vec(&request).expect("request encodes");
    let decoded: tau_proto::Event =
        tau_proto::decode_message_from_slice(&encoded).expect("request decodes");
    assert_eq!(request, decoded);
    let mut delivery = tau_proto::EventDelivery::live(tau_proto::UnixMicros::new(1), request);
    delivery.publisher = Some(tau_proto::EventPublisher::Harness);
    let encoded = tau_proto::encode_message_to_vec(&delivery).expect("delivery encodes");
    let decoded: tau_proto::EventDelivery =
        tau_proto::decode_message_from_slice(&encoded).expect("delivery decodes");
    assert_eq!(decoded.publisher, delivery.publisher);
}

/// Prevents version-only SDK updates from omitting compaction recovery
/// authority; both provider and canonical standalone failure DTOs must exist.
#[test]
fn packaged_sdk_preserves_compaction_failure_variants() {
    for provider in [
        tau_proto::ProviderFailureKind::TransientCompactionExhausted,
        tau_proto::ProviderFailureKind::LocalSummaryUnusable,
    ] {
        let encoded =
            tau_proto::encode_message_to_vec(&provider).expect("provider failure should encode");
        let decoded: tau_proto::ProviderFailureKind =
            tau_proto::decode_message_from_slice(&encoded).expect("provider failure should decode");
        assert_eq!(decoded, provider);
    }
    for standalone in [
        tau_proto::StandaloneCompactionFailureReason::TransientCompactionExhausted,
        tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable,
    ] {
        let encoded = tau_proto::encode_message_to_vec(&standalone)
            .expect("standalone failure should encode");
        let decoded: tau_proto::StandaloneCompactionFailureReason =
            tau_proto::decode_message_from_slice(&encoded)
                .expect("standalone failure should decode");
        assert_eq!(decoded, standalone);
    }
}

/// Ensures the archive includes protocol 11.1's actual source API and wire
/// field, rather than just advertising that revision over the older discovery
/// DTO.
#[test]
fn packaged_sdk_preserves_original_discovery_paths() {
    let file = tau_proto::DiscoveryAgentsFile {
        file_path: "/resolved/AGENTS.md".into(),
        display_path: Some("/original/AGENTS.md".into()),
        scope: tau_proto::DiscoveryScope::Other,
        content: "instructions".into(),
    };
    let encoded = tau_proto::encode_message_to_vec(&file).expect("discovery file should encode");
    let decoded: tau_proto::DiscoveryAgentsFile =
        tau_proto::decode_message_from_slice(&encoded).expect("discovery file should decode");
    assert_eq!(decoded, file);
}

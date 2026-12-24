//! Captured-policy prepared upload and cancellation tests using real SDK
//! frames.

use std::io::{BufReader, Cursor};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tau_client::{ClientHandle, ExtensionBuilder, TauExtension, TauExtensionRunner};
use tau_proto::{
    BlobDescriptor, BlobError, BlobKey, BlobOp, BlobResult, BlobValue, CborValue, Event,
    HarnessInputMessage, HarnessOutputMessage, PreparedImageStorage, ToolCallId, ToolCancelled,
    ToolResultContentPart, ToolStarted, ToolType, ToolUseStatus,
};

use crate::blob_image::{
    ActiveCall, BlobImageManager, DecodeCompletion, MAX_ACTIVE_READS, MediaFailure, ReadRequest,
};
use crate::read_image::{ReadImageOutput, ReadImageRequest};
use crate::tests::SharedWriter;

/// Transport-only fixture; tests never access a filesystem or real harness.
struct TestExtension;

impl TauExtension for TestExtension {
    type State = ();

    fn name(&self) -> &'static str {
        "image-upload-test"
    }

    fn register(self, _: &mut ExtensionBuilder<Self::State>) {}
}

/// Runs private manager transitions while exercising the real configured
/// writer.
fn with_manager(f: impl FnOnce(&mut BlobImageManager)) -> Vec<HarnessInputMessage> {
    let mut input = Vec::new();
    tau_proto::HarnessOutputWriter::new(&mut input)
        .write_message(&HarnessOutputMessage::Configure(tau_proto::Configure {
            blob_limits: Default::default(),
            purpose: Default::default(),
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            config: CborValue::Null,
            instance_name: "image-upload-test".parse().expect("instance"),
            tool_prefix: None,
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    let output = SharedWriter::default();
    let runtime = TauExtensionRunner::new(TestExtension)
        .start_manual_loop(Cursor::new(input), output.clone(), ())
        .expect("runtime");
    let handle: ClientHandle = runtime.handle();
    let mut manager = BlobImageManager::new(handle);
    manager.bind_session("session-old".parse().expect("session"));
    f(&mut manager);
    manager.shutdown_transport();
    drop(manager);
    runtime.finish().expect("finish writer");
    let bytes = output.into_bytes();
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(bytes.as_slice()));
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_message().expect("frame") {
        frames.push(frame);
    }
    frames
}

/// Gives the source and prepared image intentionally different
/// dimensions/bytes.
fn prepared_fixture(
    policy: PreparedImageStorage,
) -> (ToolStarted, ReadImageOutput, Vec<u8>, BlobKey) {
    let original = source_bytes();
    let original_key = descriptor(&original).key;
    let invoke = ToolStarted {
        model_visible_name: None,
        call_id: ToolCallId::new("prepared-call"),
        tool_name: tau_proto::ToolName::new("read_image"),
        agent_id: tau_proto::AgentId::parse("agent").expect("agent"),
        arguments: tau_proto::json_to_cbor(&serde_json::json!({
            "key": original_key.as_str(),
            "region": {"x":0, "y":0, "width":2, "height":1},
        })),
        originator: Default::default(),
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy {
            prepared_image_storage: policy,
            ..Default::default()
        },
    };
    let output = ReadImageRequest::from_arguments(&invoke.arguments)
        .expect("request")
        .prepare(&original)
        .expect("prepare");
    let prepared = output.provider_content[0]
        .inline_image()
        .expect("prepared inline")
        .data
        .to_vec();
    assert_ne!(prepared_descriptor(&prepared).key, original_key);
    (invoke, output, prepared, original_key)
}

/// Encodes a deterministic original independently of its cropped prepared
/// image.
fn source_bytes() -> Vec<u8> {
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4, 3)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .expect("source PNG");
    encoded.into_inner()
}

/// Produces the exact immutable descriptor expected by the upload state
/// machine.
fn descriptor(bytes: &[u8]) -> BlobDescriptor {
    BlobDescriptor::from_bytes(
        bytes,
        tau_proto::BlobIdentity::metadata(None, Some("image/png".into()))
            .expect("valid PNG blob identity"),
    )
    .expect("descriptor")
}

/// Builds the expected descriptor independently of producer metadata.
fn prepared_descriptor(bytes: &[u8]) -> BlobDescriptor {
    BlobDescriptor::from_bytes(
        bytes,
        tau_proto::BlobIdentity::metadata(None, Some("image/webp".into()))
            .expect("valid WebP blob identity"),
    )
    .expect("prepared descriptor")
}

/// Captures the sole sequential foreground request for one synthetic
/// invocation.
fn request_id(manager: &BlobImageManager, call_id: &ToolCallId) -> tau_proto::BlobRequestId {
    let ids = manager
        .requests
        .iter()
        .filter(|(_, request)| &request.call_id == call_id)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 1);
    ids[0].clone()
}

/// Replies through actual correlation, rather than directly advancing an
/// uploader.
fn respond(
    manager: &mut BlobImageManager,
    call_id: &ToolCallId,
    result: Result<BlobValue, BlobError>,
) {
    manager.handle_result(BlobResult {
        request_id: request_id(manager, call_id),
        result,
    });
}

/// Starts at the completed bounded decoder boundary with captured invocation
/// policy.
fn complete_decode(manager: &mut BlobImageManager, invoke: ToolStarted, output: ReadImageOutput) {
    complete_decode_result(manager, invoke, Ok(output));
}

/// Drives either decoder outcome through the actual framed report writer.
fn complete_decode_result(
    manager: &mut BlobImageManager,
    invoke: ToolStarted,
    result: Result<ReadImageOutput, MediaFailure>,
) {
    let cancelled = Arc::new(AtomicBool::new(false));
    manager.calls.insert(
        invoke.call_id.clone(),
        ActiveCall::Decoding {
            retry: Default::default(),
            invoke: invoke.clone(),
            cancelled: Arc::clone(&cancelled),
        },
    );
    manager.decode_active = true;
    manager
        .completions
        .lock()
        .expect("completions")
        .push_back(DecodeCompletion {
            call_id: invoke.call_id,
            cancelled,
            result,
        });
    manager.drain();
}

/// A fresh lookup asks for a replacement source without echoing its fetchable
/// key.
#[test]
fn missing_image_source_reports_actionable_tool_error() {
    let (invoke, _, _, _) = prepared_fixture(PreparedImageStorage::Blob);
    let frames = with_manager(|manager| {
        manager.start(invoke.clone());
        let first = request_id(manager, &invoke.call_id);
        respond(manager, &invoke.call_id, Err(BlobError::Busy));
        assert!(manager.requests.is_empty());
        manager.retry_due(manager.retry_deadline().expect("parked Open"));
        assert_ne!(first, request_id(manager, &invoke.call_id));
        respond(manager, &invoke.call_id, Err(BlobError::NotFound));
    });
    let terminal = terminals(&frames);
    let [Event::ToolErrorReported(error)] = terminal.as_slice() else {
        panic!("one tool error")
    };
    assert_eq!(error.message, "media-blob-not-found");
    let detail = tau_proto::ToolResponse::from_cbor(error.details.as_ref().expect("diagnostic"));
    assert_eq!(
        detail.body,
        "blob was not found; import or upload the source again"
    );
}

/// Invalid crops reach the model as a specific error and preserved source-size
/// diagnostic, without an image fallback or echoed tool arguments.
#[test]
fn invalid_crop_reports_specific_model_error() {
    let (mut invoke, _, _, original_key) = prepared_fixture(PreparedImageStorage::Blob);
    invoke.arguments = tau_proto::json_to_cbor(&serde_json::json!({
        "key": original_key.as_str(),
        "region": {"x": 4, "y": 0, "width": 1, "height": 1},
    }));
    let error = ReadImageRequest::from_arguments(&invoke.arguments)
        .expect("request")
        .prepare(&source_bytes())
        .err()
        .expect("out of bounds");
    let frames = with_manager(|manager| complete_decode_result(manager, invoke, Err(error.into())));
    let terminal = terminals(&frames);
    let [Event::ToolErrorReported(error)] = terminal.as_slice() else {
        panic!("one error");
    };
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        error.details.as_ref().expect("diagnostic"),
        tau_proto::ProviderToolResultStatus::Error {
            message: &error.message,
        },
        &mut text,
    )
    .expect("render");
    assert_eq!(
        text,
        "error: image-region-out-of-bounds\n\nargument `region` (4,0 1x1) is outside oriented source 4x3"
    );
}
/// Responds to Begin and verifies every prepared chunk before Finalize is
/// admitted.
fn write_prepared(manager: &mut BlobImageManager, call_id: &ToolCallId, expected: &[u8]) {
    respond(
        manager,
        call_id,
        Ok(BlobValue::Upload {
            upload: "prepared-upload".parse().expect("upload"),
        }),
    );
    let mut collected = Vec::new();
    loop {
        match manager
            .calls
            .get(call_id)
            .expect("call")
            .next_op()
            .expect("operation")
        {
            BlobOp::Write { offset, bytes, .. } => {
                assert_eq!(offset, collected.len() as u64);
                assert!(bytes.len() <= tau_proto::BLOB_CHUNK_BYTES);
                collected.extend_from_slice(&bytes);
                respond(
                    manager,
                    call_id,
                    Ok(BlobValue::Written {
                        next_offset: collected.len() as u64,
                    }),
                );
            }
            BlobOp::Finalize { .. } => break,
            _ => panic!("upload sequence"),
        }
    }
    assert_eq!(collected, expected);
}

/// Filters ordinary reported terminals without interpreting transfer frames.
fn terminals(frames: &[HarnessInputMessage]) -> Vec<&Event> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit)
                if matches!(
                    emit.event.as_ref(),
                    Event::ToolResultReported(_)
                        | Event::ToolErrorReported(_)
                        | Event::ToolCancelledReported(_)
                ) =>
            {
                Some(emit.event.as_ref())
            }
            _ => None,
        })
        .collect()
}

/// Blob mode reports only the prepared digest after verified Finalize; the
/// source key and bytes are not substituted for transformed canonical content.
#[test]
fn prepared_upload_reports_exact_reference_only_after_finalize() {
    let (invoke, output, prepared, original) = prepared_fixture(PreparedImageStorage::Blob);
    let expected = prepared_descriptor(&prepared);
    let frames = with_manager(|manager| {
        complete_decode(manager, invoke.clone(), output);
        assert!(matches!(
            manager.calls[&invoke.call_id],
            ActiveCall::Uploading { .. }
        ));
        write_prepared(manager, &invoke.call_id, &prepared);
        respond(
            manager,
            &invoke.call_id,
            Ok(BlobValue::Descriptor(expected.clone())),
        );
        assert!(manager.calls.is_empty());
        assert!(manager.requests.is_empty());
    });
    let terminal = terminals(&frames);
    assert_eq!(terminal.len(), 1);
    let Event::ToolResultReported(result) = terminal[0] else {
        panic!("success");
    };
    let [ToolResultContentPart::ImageReference(reference)] = result.provider_content.as_slice()
    else {
        panic!("reference only");
    };
    assert_eq!(reference.blob, expected);
    assert_ne!(reference.blob.key, original);
    assert_eq!((reference.width, reference.height), (2, 1));
    assert_eq!(result.call_id, invoke.call_id);
    let finalization = frames
        .iter()
        .position(|frame| {
            matches!(frame,
        HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Finalize { .. }))
        })
        .expect("finalize");
    let terminal_position = frames.iter().position(|frame| matches!(frame,
        HarnessInputMessage::Emit(emit) if matches!(emit.event.as_ref(), Event::ToolResultReported(_)))).expect("terminal");
    assert!(finalization < terminal_position);
}

/// Default/Inline output never starts a prepared upload, even with blob
/// access.
#[test]
fn inline_policy_preserves_typed_bytes_without_prepared_storage() {
    let (invoke, output, prepared, _) = prepared_fixture(PreparedImageStorage::Inline);
    let frames = with_manager(|manager| complete_decode(manager, invoke, output));
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, HarnessInputMessage::BlobRequest(_)))
    );
    let terminal = terminals(&frames);
    let [Event::ToolResultReported(result)] = terminal.as_slice() else {
        panic!("one result");
    };
    assert_eq!(
        result.provider_content[0]
            .inline_image()
            .expect("inline")
            .data
            .as_ref(),
        prepared
    );
}

/// Wrong digests or sizes fail the tool without silently falling back to
/// inline.
#[test]
fn prepared_upload_rejects_wrong_final_descriptor_without_fallback() {
    for wrong_size in [false, true] {
        let (invoke, output, prepared, _) = prepared_fixture(PreparedImageStorage::Blob);
        let mut wrong = prepared_descriptor(&prepared);
        if wrong_size {
            wrong.size = tau_proto::BlobSize::new(prepared.len() as u64 + 1).expect("size");
        } else {
            let mut changed = prepared.clone();
            changed[0] ^= 1;
            wrong = prepared_descriptor(&changed);
        }
        let frames = with_manager(|manager| {
            complete_decode(manager, invoke.clone(), output);
            write_prepared(manager, &invoke.call_id, &prepared);
            let id = request_id(manager, &invoke.call_id);
            manager.handle_result(BlobResult {
                request_id: id.clone(),
                result: Ok(BlobValue::Descriptor(wrong.clone())),
            });
            manager.handle_result(BlobResult {
                request_id: id,
                result: Ok(BlobValue::Descriptor(wrong)),
            });
            assert!(manager.calls.is_empty());
        });
        assert!(matches!(
            terminals(&frames).as_slice(),
            [Event::ToolErrorReported(_)]
        ));
        assert!(frames.iter().any(|frame| matches!(frame,
            HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Abort { .. }))));
    }
}

/// Builds the harness-owned cancellation corresponding to one captured call.
fn cancellation(invoke: &ToolStarted) -> ToolCancelled {
    ToolCancelled {
        output: None,
        captured_output: None,
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        tool_type: ToolType::Function,
        presentation: Default::default(),
        display: None,
    }
}

/// Cancellation at allocation, writing, or finalization emits one terminal;
/// a late successful Finalize remains an unknown shared-object outcome.
#[test]
fn prepared_upload_cancellation_retires_every_transfer_stage() {
    for stage in 0..3 {
        let (invoke, output, prepared, _) = prepared_fixture(PreparedImageStorage::Blob);
        let frames = with_manager(|manager| {
            complete_decode(manager, invoke.clone(), output);
            match stage {
                0 => {}
                1 => respond(
                    manager,
                    &invoke.call_id,
                    Ok(BlobValue::Upload {
                        upload: "prepared-upload".parse().expect("upload"),
                    }),
                ),
                _ => write_prepared(manager, &invoke.call_id, &prepared),
            }
            let id = request_id(manager, &invoke.call_id);
            manager.cancel(&cancellation(&invoke));
            manager.cancel(&cancellation(&invoke));
            assert!(manager.calls.is_empty());
            assert!(manager.requests.is_empty());
            assert_eq!(manager.cleanup_allocations.len(), usize::from(stage == 0));
            let late = match stage {
                0 => BlobValue::Upload {
                    upload: "late-upload".parse().expect("upload"),
                },
                1 => BlobValue::Written {
                    next_offset: prepared.len() as u64,
                },
                _ => BlobValue::Descriptor(prepared_descriptor(&prepared)),
            };
            manager.handle_result(BlobResult {
                request_id: id,
                result: Ok(late),
            });
            assert!(manager.cleanup_allocations.is_empty());
        });
        assert!(matches!(
            terminals(&frames).as_slice(),
            [Event::ToolCancelledReported(_)]
        ));
        assert_eq!(frames.iter().filter(|frame| matches!(frame,
            HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Abort { .. }))).count(), 1);
        assert_eq!(frames.iter().filter(|frame| matches!(frame,
            HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Begin { .. }))).count(), 1);
    }
}

/// Persistent overload exhausts one finite budget without inline fallback.
#[test]
fn prepared_upload_busy_fails_once_without_inline_fallback() {
    for stage in 0..3 {
        let (invoke, output, prepared, _) = prepared_fixture(PreparedImageStorage::Blob);
        let frames = with_manager(|manager| {
            complete_decode(manager, invoke.clone(), output);
            match stage {
                0 => {}
                1 => respond(
                    manager,
                    &invoke.call_id,
                    Ok(BlobValue::Upload {
                        upload: "prepared-upload".parse().expect("upload"),
                    }),
                ),
                _ => write_prepared(manager, &invoke.call_id, &prepared),
            }
            for _ in 0..6 {
                respond(manager, &invoke.call_id, Err(BlobError::Busy));
                assert!(manager.requests.is_empty());
                manager.retry_due(manager.retry_deadline().expect("parked"));
            }
            respond(manager, &invoke.call_id, Err(BlobError::Busy));
            assert!(manager.calls.is_empty());
            assert!(manager.requests.is_empty());
        });
        let terminal = terminals(&frames);
        let [Event::ToolErrorReported(error)] = terminal.as_slice() else {
            panic!("one error");
        };
        assert_eq!(error.message, "media-read-busy");
        assert_eq!(
            tau_proto::cbor_text_field(error.details.as_ref().expect("diagnostic"), "body")
                .as_deref(),
            Some("blob storage is busy")
        );
        assert_eq!(frames.iter().filter(|frame| matches!(frame,
            HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Begin { .. }))).count(), if stage == 0 { 7 } else { 1 });
    }
}

/// Session retirement keeps unknown allocation cleanup bound to its original
/// session, while transport retirement discards all late-response authority.
#[test]
fn prepared_upload_shutdown_preserves_only_captured_cleanup_authority() {
    for transport_closed in [false, true] {
        let (invoke, output, _, _) = prepared_fixture(PreparedImageStorage::Blob);
        let frames = with_manager(|manager| {
            complete_decode(manager, invoke.clone(), output);
            let id = request_id(manager, &invoke.call_id);
            if transport_closed {
                manager.shutdown_transport();
            } else {
                manager.shutdown_session();
                manager.bind_session("session-new".parse().expect("new session"));
            }
            manager.handle_result(BlobResult {
                request_id: id,
                result: Ok(BlobValue::Upload {
                    upload: "late-upload".parse().expect("upload"),
                }),
            });
            assert!(manager.calls.is_empty());
            assert!(manager.cleanup_allocations.is_empty());
        });
        assert!(terminals(&frames).is_empty());
        let aborts = frames
            .iter()
            .filter_map(|frame| match frame {
                HarnessInputMessage::BlobRequest(request)
                    if matches!(request.op, BlobOp::Abort { .. }) =>
                {
                    Some(request)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(aborts.len(), usize::from(!transport_closed));
        for request in aborts {
            assert_eq!(request.expected_session_id.as_str(), "session-old");
        }
    }
}

/// A stale decoder completion must not remove or upload for a reused call id,
/// regardless of whether its successor is downloading or awaiting decode.
#[test]
fn stale_decoder_completion_cannot_claim_a_successor_invocation() {
    for downloading in [false, true] {
        let (invoke, stale, _, _) = prepared_fixture(PreparedImageStorage::Blob);
        let (successor, fresh, expected, _) = prepared_fixture(PreparedImageStorage::Inline);
        let frames = with_manager(|manager| {
            let old_token = Arc::new(AtomicBool::new(true));
            let new_token = Arc::new(AtomicBool::new(false));
            if downloading {
                manager.start(successor.clone());
            } else {
                manager.calls.insert(
                    successor.call_id.clone(),
                    ActiveCall::Decoding {
                        retry: Default::default(),
                        invoke: successor.clone(),
                        cancelled: Arc::clone(&new_token),
                    },
                );
            }
            manager.decode_active = true;
            manager
                .completions
                .lock()
                .expect("queue")
                .push_back(DecodeCompletion {
                    call_id: invoke.call_id.clone(),
                    cancelled: old_token,
                    result: Ok(stale),
                });
            manager.drain();
            assert!(manager.calls.contains_key(&successor.call_id));
            assert_eq!(manager.requests.len(), usize::from(downloading));
            if !downloading {
                manager
                    .completions
                    .lock()
                    .expect("queue")
                    .push_back(DecodeCompletion {
                        call_id: successor.call_id.clone(),
                        cancelled: new_token,
                        result: Ok(fresh),
                    });
                manager.drain();
            }
        });
        if downloading {
            assert!(terminals(&frames).is_empty());
        } else {
            let terminal = terminals(&frames);
            let [Event::ToolResultReported(result)] = terminal.as_slice() else {
                panic!("fresh inline result");
            };
            assert_eq!(
                result.provider_content[0]
                    .inline_image()
                    .expect("inline")
                    .data
                    .as_ref(),
                expected
            );
        }
        assert!(!frames.iter().any(|frame| matches!(frame,
            HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Begin { .. }))));
    }
}

/// Duplicate starts cannot replace a live invocation's captured Inline policy.
#[test]
fn duplicate_image_start_preserves_original_policy_and_transfer() {
    let (invoke, _, _, _) = prepared_fixture(PreparedImageStorage::Inline);
    let mut duplicate = invoke.clone();
    duplicate.invocation_policy.prepared_image_storage = PreparedImageStorage::Blob;
    let frames = with_manager(|manager| {
        manager.start(invoke.clone());
        let original = request_id(manager, &invoke.call_id);
        manager.start(duplicate);
        assert_eq!(request_id(manager, &invoke.call_id), original);
        assert_eq!(
            manager.calls[&invoke.call_id]
                .invoke()
                .invocation_policy
                .prepared_image_storage,
            PreparedImageStorage::Inline
        );
    });
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(frame,
        HarnessInputMessage::BlobRequest(request) if matches!(request.op, BlobOp::Open { .. })))
            .count(),
        1
    );
    assert!(terminals(&frames).is_empty());
}

/// Uploads and canceled Begins share the same eight-call bound with downloads.
#[test]
fn prepared_upload_and_late_begin_cleanup_share_call_capacity() {
    let frames = with_manager(|manager| {
        for index in 0..MAX_ACTIVE_READS {
            let (mut invoke, output, _, _) = prepared_fixture(PreparedImageStorage::Blob);
            invoke.call_id = ToolCallId::new(format!("upload-{index}"));
            complete_decode(manager, invoke, output);
        }
        assert_eq!(manager.calls.len(), MAX_ACTIVE_READS);
        let invokes = manager
            .calls
            .values()
            .map(|call| call.invoke().clone())
            .collect::<Vec<_>>();
        for invoke in invokes {
            manager.cancel(&cancellation(&invoke));
        }
        assert_eq!(manager.cleanup_allocations.len(), MAX_ACTIVE_READS);
        let (mut next, _, _, _) = prepared_fixture(PreparedImageStorage::Blob);
        next.call_id = ToolCallId::new("overloaded");
        manager.start(next.clone());
        assert!(manager.calls.is_empty());
        let id = manager
            .cleanup_allocations
            .keys()
            .next()
            .expect("pending Begin")
            .clone();
        manager.handle_result(BlobResult {
            request_id: id,
            result: Ok(BlobValue::Upload {
                upload: "late-upload".parse().expect("upload"),
            }),
        });
        next.call_id = ToolCallId::new("replacement");
        manager.start(next);
        assert_eq!(
            manager.calls.len() + manager.cleanup_allocations.len(),
            MAX_ACTIVE_READS
        );
    });
    assert_eq!(
        terminals(&frames)
            .iter()
            .filter(|event| matches!(event, Event::ToolCancelledReported(_)))
            .count(),
        MAX_ACTIVE_READS
    );
    assert_eq!(
        terminals(&frames)
            .iter()
            .filter(|event| matches!(event, Event::ToolErrorReported(_)))
            .count(),
        1
    );
}

/// The prepared transfer keeps the existing sequential one-MiB chunk bound.
#[test]
fn prepared_upload_chunks_without_a_semantic_inline_copy() {
    let (invoke, mut output, _, _) = prepared_fixture(PreparedImageStorage::Blob);
    let ToolResultContentPart::Image(image) = &mut output.provider_content[0] else {
        panic!("fixture");
    };
    let prepared = vec![7; tau_proto::BLOB_CHUNK_BYTES + 5];
    image.data = Arc::from(prepared.clone());
    let frames = with_manager(|manager| {
        complete_decode(manager, invoke.clone(), output);
        write_prepared(manager, &invoke.call_id, &prepared);
        respond(
            manager,
            &invoke.call_id,
            Ok(BlobValue::Descriptor(prepared_descriptor(&prepared))),
        );
    });
    let chunks = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::BlobRequest(request) => match &request.op {
                BlobOp::Write { bytes, .. } => Some(bytes.len()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(chunks, [tau_proto::BLOB_CHUNK_BYTES, 5]);
    let terminal = terminals(&frames);
    let [Event::ToolResultReported(result)] = terminal.as_slice() else {
        panic!("reference result");
    };
    assert!(result.provider_content[0].is_media_reference());
}

/// Even an invalid internal prepared result cannot exceed the image upload
/// bound.
#[test]
fn oversized_prepared_upload_fails_before_begin() {
    let (invoke, mut output, _, _) = prepared_fixture(PreparedImageStorage::Blob);
    let ToolResultContentPart::Image(image) = &mut output.provider_content[0] else {
        panic!("fixture");
    };
    image.data = Arc::from(vec![0; crate::read_image::MAX_ENCODED_BYTES + 1]);
    let frames = with_manager(|manager| complete_decode(manager, invoke, output));
    assert!(matches!(
        terminals(&frames).as_slice(),
        [Event::ToolErrorReported(_)]
    ));
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, HarnessInputMessage::BlobRequest(_)))
    );
}

/// The real utility loop retains Blob policy across download, off-loop
/// crop, upload and terminal reporting. Only this synthetic harness selects
/// Blob; production policy remains Inline until admission and provider
/// resolution exist.
#[cfg(unix)]
#[test]
fn utility_loop_uploads_prepared_bytes_before_reference_terminal() {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Duration;

    let original = source_bytes();
    let (invoke, _, prepared, original_key) = prepared_fixture(PreparedImageStorage::Blob);
    let expected = prepared_descriptor(&prepared);
    let (harness, extension) = UnixStream::pair().expect("socket pair");
    harness
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("bounded fixture");
    let input = extension.try_clone().expect("extension reader");
    let worker = thread::spawn(move || crate::run(input, extension).expect("utility loop"));
    let shutdown = harness.try_clone().expect("shutdown");
    let mut reader =
        tau_proto::HarnessInputReader::new(BufReader::new(harness.try_clone().expect("reader")));
    let mut writer = tau_proto::HarnessOutputWriter::new(harness);
    assert!(matches!(
        reader.read_message().expect("hello"),
        Some(HarnessInputMessage::Hello(_))
    ));
    writer
        .write_message(&HarnessOutputMessage::Configure(tau_proto::Configure {
            blob_limits: Default::default(),
            purpose: Default::default(),
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            config: tau_proto::json_to_cbor(&serde_json::json!({"papercut":{"enable":false}})),
            instance_name: "std-utils".parse().expect("instance"),
            tool_prefix: None,
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("configure flush");
    loop {
        let frame = reader
            .read_message()
            .expect("startup")
            .expect("connected during startup");
        if matches!(frame, HarnessInputMessage::Ready(_)) {
            break;
        }
    }
    for event in [
        Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "upload-session".parse().expect("session"),
            reason: tau_proto::SessionStartReason::Initial,
        }),
        Event::ToolStarted(invoke.clone()),
    ] {
        writer
            .write_message(&HarnessOutputMessage::deliver_live(
                tau_proto::UnixMicros::new(1),
                event,
            ))
            .expect("delivery");
    }
    writer.flush().expect("delivery flush");
    let mut uploaded = Vec::new();
    let mut finalized = false;
    let mut closed = false;
    loop {
        match reader
            .read_message()
            .expect("utility output")
            .expect("connected")
        {
            HarnessInputMessage::BlobRequest(request) => {
                assert_eq!(request.expected_session_id.as_str(), "upload-session");
                let value = match request.op {
                    BlobOp::Open { key } => {
                        assert_eq!(key, original_key);
                        BlobValue::Opened {
                            read: "original-read".parse().expect("read"),
                            descriptor: descriptor(&original),
                        }
                    }
                    BlobOp::Read { offset, .. } => {
                        assert_eq!(offset, 0);
                        BlobValue::Chunk {
                            offset,
                            bytes: original.clone(),
                            eof: true,
                        }
                    }
                    BlobOp::Close { .. } => {
                        closed = true;
                        BlobValue::Done
                    }
                    BlobOp::Begin { size, identity } => {
                        assert!(closed, "source transfer releases its slot before upload");
                        assert_eq!(size, expected.size);
                        assert_eq!(identity, expected.identity);
                        BlobValue::Upload {
                            upload: "prepared-upload".parse().expect("upload"),
                        }
                    }
                    BlobOp::Write { offset, bytes, .. } => {
                        assert_eq!(offset, uploaded.len() as u64);
                        uploaded.extend_from_slice(&bytes);
                        BlobValue::Written {
                            next_offset: uploaded.len() as u64,
                        }
                    }
                    BlobOp::Finalize { .. } => {
                        assert_eq!(uploaded, prepared);
                        finalized = true;
                        BlobValue::Descriptor(expected.clone())
                    }
                    _ => panic!("unexpected transfer"),
                };
                writer
                    .write_message(&HarnessOutputMessage::BlobResult(Box::new(BlobResult {
                        request_id: request.request_id,
                        result: Ok(value),
                    })))
                    .expect("response");
                writer.flush().expect("response flush");
            }
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ToolResultReported(result) => {
                    assert!(finalized);
                    assert_eq!(result.call_id, invoke.call_id);
                    let [ToolResultContentPart::ImageReference(image)] =
                        result.provider_content.as_slice()
                    else {
                        panic!("no semantic inline payload");
                    };
                    assert_eq!(image.media_type, tau_proto::ImageMediaType::Webp);
                    assert_eq!(image.blob, expected);
                    break;
                }
                Event::ToolErrorReported(error) => panic!("unexpected error: {}", error.message),
                _ => {}
            },
            _ => {}
        }
    }
    shutdown.shutdown(Shutdown::Write).expect("close input");
    worker.join().expect("utility thread");
}

/// Recognize container signatures without requiring decodable streams or
/// stripping metadata. Verify the exact bytes and MIME in the durable identity.
#[test]
fn audio_prepared_upload_preserves_original_files() {
    for (original, mime) in [
        (b"RIFF\0\0\0\0WAVELISTmetadata".as_slice(), "audio/wav"),
        (b"RF64\xff\xff\xff\xffWAVEds64", "audio/wav"),
        (b"OggS\0OpusHead", "audio/ogg"),
        (b"ID3metadata", "audio/mpeg"),
        (b"\xff\xfb\x90\x64", "audio/mpeg"),
        (b"\0\0\0\x20ftypM4A ", "audio/mp4"),
        (b"\0\0\0\x20ftypisom", "audio/mp4"),
        (b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm", "audio/webm"),
    ] {
        let (mut invoke, _, _, _) = prepared_fixture(PreparedImageStorage::Blob);
        invoke.tool_name = tau_proto::ToolName::new("read_audio");
        let key = descriptor(original).key;
        let output = crate::read_audio::prepare(&key, original).expect("recognized source");
        assert_eq!(
            tau_proto::ToolResponse::from_cbor(&output.result).render(),
            format!("mime_type: {mime}")
        );
        let expected = tau_proto::BlobDescriptor::from_bytes(
            original,
            tau_proto::BlobIdentity::metadata(None, Some(mime.into())).expect("identity"),
        )
        .expect("descriptor");
        let frames = with_manager(|manager| {
            complete_decode(manager, invoke.clone(), output);
            write_prepared(manager, &invoke.call_id, original);
            respond(
                manager,
                &invoke.call_id,
                Ok(BlobValue::Descriptor(expected.clone())),
            );
        });
        let terminal = terminals(&frames);
        let [Event::ToolResultReported(result)] = terminal.as_slice() else {
            panic!("expected success: {terminal:?}")
        };
        let display = result.display.as_ref().expect("audio result display");
        assert_eq!(display.args, tau_proto::blob_uri(&key));
        assert_eq!(display.info_chips, [mime]);
        assert_eq!(display.stats.bytes, Some(original.len() as u64));
        assert_eq!(display.status, ToolUseStatus::Success);
        assert_eq!(
            result.provider_content,
            [ToolResultContentPart::AudioReference(
                tau_proto::AudioReference { blob: expected }
            )]
        );
    }

    for unknown in [
        b"RIFF\0\0\0\0WEBP".as_slice(),
        b"\0\0\0\x20ftypavif",
        b"\x1a\x45\xdf\xa3\x42\x82\x88matroskawebm",
        b"",
        b"unknown",
    ] {
        assert!(crate::read_audio::prepare(&descriptor(b"source").key, unknown).is_err());
    }
}

/// Accepted audio locators survive failure and cancellation; rejected raw
/// arguments produce neither a locator nor a storage request.
#[test]
fn audio_pending_and_terminal_rows_keep_only_the_validated_source() {
    let (mut invoke, _, _, key) = prepared_fixture(PreparedImageStorage::Inline);
    invoke.tool_name = tau_proto::ToolName::new("read_audio");
    invoke.arguments = tau_proto::json_to_cbor(&serde_json::json!({
        "key": format!("<{}>", tau_proto::blob_uri(&key)),
    }));
    invoke.call_id = ToolCallId::new("missing-audio");
    let mut cancelled = invoke.clone();
    cancelled.call_id = ToolCallId::new("cancelled-audio");
    let mut invalid = invoke.clone();
    invalid.call_id = ToolCallId::new("invalid-audio");
    invalid.arguments = tau_proto::json_to_cbor(&serde_json::json!({"key": "private\npath"}));
    let mut unsupported = invoke.clone();
    unsupported.call_id = ToolCallId::new("unsupported-audio");
    let frames = with_manager(|manager| {
        manager.start_audio(invoke.clone());
        respond(manager, &invoke.call_id, Err(BlobError::NotFound));
        manager.start_audio(cancelled.clone());
        let request_id = request_id(manager, &cancelled.call_id);
        manager.cancel_request(&tau_proto::ToolCancelRequest {
            target_call_id: cancelled.call_id.clone(),
        });
        manager.handle_result(BlobResult {
            request_id,
            result: Err(BlobError::NotFound),
        });
        manager.start_audio(invalid);
        complete_decode_result(
            manager,
            unsupported,
            ReadRequest::Audio(key.clone()).prepare(b"unsupported bytes"),
        );
    });
    let mut rows = Vec::new();
    let mut opens = 0;
    for frame in frames {
        let (id, display) = match frame {
            HarnessInputMessage::BlobRequest(request) => {
                assert!(matches!(request.op, BlobOp::Open { key: opened } if opened == key));
                opens += 1;
                continue;
            }
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ToolProgressReported(progress) => {
                    assert!(progress.message.is_none() && progress.progress.is_none());
                    (progress.call_id, progress.display)
                }
                Event::ToolErrorReported(error) => {
                    let expected = match error.call_id.as_str() {
                        "missing-audio" => "media-blob-not-found",
                        "invalid-audio" => "invalid-blob-reference",
                        "unsupported-audio" => "unsupported-audio-format",
                        _ => panic!("unexpected audio error"),
                    };
                    assert_eq!(error.message, expected);
                    (error.call_id, error.display)
                }
                Event::ToolCancelledReported(cancelled) => (cancelled.call_id, cancelled.display),
                Event::ToolResultReported(_) => panic!("unexpected audio result"),
                _ => continue,
            },
            _ => continue,
        };
        let display = display.expect("audio display");
        let expected_args = if id.as_str() == "invalid-audio" {
            String::new()
        } else {
            tau_proto::blob_uri(&key)
        };
        assert_eq!(display.args, expected_args);
        assert!(display.payload.is_none() && display.stats.is_empty());
        match (id.as_str(), display.status) {
            ("missing-audio", ToolUseStatus::Error) => {
                assert_eq!(display.status_text, "blob not found");
            }
            ("invalid-audio", ToolUseStatus::Error) => {
                assert_eq!(display.status_text, "invalid blob reference");
            }
            ("unsupported-audio", ToolUseStatus::Error) => {
                assert_eq!(display.status_text, "unsupported audio format");
            }
            _ => {}
        }
        rows.push((id.to_string(), display.status));
    }
    assert_eq!(opens, 2);
    assert_eq!(
        rows,
        [
            ("missing-audio".into(), ToolUseStatus::InProgress),
            ("missing-audio".into(), ToolUseStatus::Error),
            ("cancelled-audio".into(), ToolUseStatus::InProgress),
            ("cancelled-audio".into(), ToolUseStatus::Warning),
            ("invalid-audio".into(), ToolUseStatus::Error),
            ("unsupported-audio".into(), ToolUseStatus::Error),
        ]
    );
}

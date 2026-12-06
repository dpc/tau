use std::sync::mpsc;

use tau_proto::{BlobError, BlobOp, BlobRequest, BlobValue};

use super::*;
use crate::event::ChannelSink;
use crate::event_log::EventLog;
use crate::harness::{ExtensionActivationStage, ExtensionFrameAdmission};

mod identity;
mod trace_export;
mod ui;

/// Whole-store UI discovery must not silently grant configured extensions
/// enumeration.
#[test]
fn configured_blob_extensions_cannot_enumerate() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness(temp.path()).expect("test harness");
    let sink = connect_activated_blob_extension(&mut h);
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            BlobOp::List {
                prefix: "".into(),
                limit: 10
            }
        ),
        Err(BlobError::Permission)
    );
    assert!(h.runtime_io.blobs.is_none());
    assert!(!temp.path().join("blobs").exists());
}

/// A stalled configured recipient is disconnected on blob egress overflow;
/// other connections remain live and late completions cannot revive the peer.
#[test]
fn blob_egress_overflow_disconnects_only_the_stalled_recipient() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let connection = crate::test_connection_id("stalled-blobs");
    let log = EventLog::new();
    let (writer_tx, _writer_rx) = mpsc::channel();
    let sink = ChannelSink::new(
        &writer_tx,
        Arc::clone(&log),
        h.runtime_io.tx.clone(),
        connection.clone(),
    )
    .expect("stalled writer follower");
    h.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(connection.clone()),
            name: crate::test_extension_name("stalled-blobs"),
            kind: tau_proto::ClientKind::Tool,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(sink),
    ));
    mark_connected_test_extension_configured(
        &mut h,
        "stalled-blobs",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    let _healthy = connect_test_client(&mut h, "healthy", tau_proto::ClientKind::Ui);
    for _ in 0..8 {
        h.send_blob_result(
            &connection,
            tau_proto::BlobResult {
                request_id: "retry".parse().expect("request"),
                result: Ok(BlobValue::Chunk {
                    offset: 0,
                    bytes: vec![1; tau_proto::BLOB_CHUNK_BYTES],
                    eof: false,
                }),
            },
        );
        assert!(h.runtime_io.bus.connection(&connection).is_some());
    }
    for _ in 0..2 {
        h.send_blob_result(
            &connection,
            tau_proto::BlobResult {
                request_id: "retry".parse().expect("request"),
                result: Err(BlobError::Busy),
            },
        );
        assert!(h.runtime_io.bus.connection(&connection).is_none());
        assert!(
            h.runtime_io
                .bus
                .connection(&crate::test_connection_id("healthy"))
                .is_some()
        );
    }
}

fn request(h: &Harness, op: BlobOp) -> BlobRequest {
    BlobRequest {
        request_id: "blob-test".parse().expect("valid request"),
        expected_session_id: h.session_runtime.current_session_id.clone(),
        op,
    }
}

fn rpc(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    op: BlobOp,
) -> Result<BlobValue, BlobError> {
    assert_eq!(
        h.extensions.entries["blob-test"].state,
        path_crate_extension::ExtensionState::Ready
    );
    assert!(
        !h.extensions
            .ready_received
            .contains(&crate::test_connection_id("blob-test"))
    );
    let request = request(h, op);
    h.handle_extension_message(
        &crate::test_connection_id("blob-test"),
        HarnessInputMessage::BlobRequest(request),
    )
    .expect("blob request admission");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        {
            let mut frames = sink.lock().expect("response sink");
            if let Some(index) = frames
                .iter()
                .position(|frame| matches!(&frame.frame, HarnessOutputMessage::BlobResult(_)))
            {
                let frame = frames.remove(index);
                let HarnessOutputMessage::BlobResult(result) = frame.frame else {
                    unreachable!()
                };
                assert_eq!(result.request_id.as_str(), "blob-test");
                return result.result;
            }
        }
        assert!(Instant::now() < deadline);
        if let Ok(HarnessEvent::Command(command)) =
            h.runtime_io.rx.recv_timeout(Duration::from_millis(100))
        {
            h.handle_harness_command(command)
                .expect("worker completion");
        }
    }
}

/// Complete a configured extension's real Ready transition for blob RPC
/// admission tests.
fn connect_activated_blob_extension(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let connection_id = crate::test_connection_id("blob-test");
    let sink = connect_test_client(h, "blob-test", tau_proto::ClientKind::Tool);
    mark_connected_test_extension_configured(
        h,
        "blob-test",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut(&connection_id)
        .expect("configured blob extension")
        .state = path_crate_extension::ExtensionState::Handshaking;
    h.extensions
        .activation_staging
        .insert(connection_id.clone(), ExtensionActivationStage::default());
    h.extensions.initial_tool_preflight_complete = true;
    h.handle_extension_message(&connection_id, TestMessage::Ready(Default::default()))
        .expect("Ready activation");
    sink
}

/// Blob RPC remains illegal before Ready and isolates the configured peer
/// without starting blob storage work or returning a directed result.
#[test]
fn blob_request_before_ready_remains_a_protocol_failure() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let connection_id = crate::test_connection_id("blob-test");
    let sink = connect_test_client(&mut h, "blob-test", tau_proto::ClientKind::Tool);
    mark_connected_test_extension_configured(
        &mut h,
        "blob-test",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut(&connection_id)
        .expect("configured blob extension")
        .state = path_crate_extension::ExtensionState::Handshaking;

    h.handle_extension_message(
        &connection_id,
        HarnessInputMessage::BlobRequest(request(&h, BlobOp::Available)),
    )
    .expect("protocol failure is isolated");

    assert_eq!(
        h.extensions.entries["blob-test"].state,
        path_crate_extension::ExtensionState::Disconnected
    );
    assert!(h.runtime_io.blobs.is_none());
    assert!(
        sink.lock()
            .expect("response sink")
            .iter()
            .all(|frame| { !matches!(frame.frame, HarnessOutputMessage::BlobResult(_)) })
    );
}

/// Real Ready activation must admit Blob RPC in steady state without
/// disconnecting its configured extension; bounded worker completion and
/// directed sink routing then compose without journaling bytes.
#[test]
fn blob_rpc_roundtrip_is_directed_and_allows_persistent_ephemeral_sessions() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness_ephemeral(temp.path()).expect("ephemeral harness");
    let sink = connect_activated_blob_extension(&mut h);
    assert_eq!(rpc(&mut h, &sink, BlobOp::Available), Ok(BlobValue::Done));
    assert!(
        h.runtime_io
            .bus
            .connection(&crate::test_connection_id("blob-test"))
            .is_some()
    );
    let bytes = b"original binary\0\xff".to_vec();
    let mut upload = tau_client::BlobUpload::new(bytes.clone()).expect("bounded original");
    while let Some(op) = upload.next_op() {
        upload
            .accept(rpc(&mut h, &sink, op).expect("upload RPC"))
            .expect("upload response");
    }
    let key = upload
        .descriptor()
        .expect("published descriptor")
        .key
        .clone();
    let mut download = tau_client::BlobDownload::new(key);
    while let Some(op) = download.next_op() {
        download
            .accept(rpc(&mut h, &sink, op).expect("read RPC"))
            .expect("read response");
    }
    assert_eq!(download.into_bytes().expect("verified original"), bytes);
    assert!(temp.path().join("blobs").exists());
    assert!(
        !temp.path().join("sessions/s1").exists(),
        "explicit blobs do not enable ephemeral journals"
    );
}

/// Startup policy reaches the lazy RPC worker rather than silently reverting
/// to its default; rejecting an oversized Begin does not consume transfer
/// slots.
#[test]
fn blob_rpc_enforces_accepted_startup_limit() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness_ephemeral(temp.path()).expect("ephemeral harness");
    h.config.accepted_harness_settings.blob_limits.stored_bytes =
        tau_proto::BlobSize::new(1).expect("small policy");
    let sink = connect_activated_blob_extension(&mut h);
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            BlobOp::Begin {
                size: tau_proto::BlobSize::new(2).expect("over-limit size"),
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
            }
        ),
        Err(BlobError::Invalid),
    );
    assert!(matches!(
        rpc(
            &mut h,
            &sink,
            BlobOp::Begin {
                size: tau_proto::BlobSize::new(1).expect("exact-limit size"),
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
            }
        ),
        Ok(BlobValue::Upload { .. }),
    ));
}

/// Memory-only mode rejects availability and writes before constructing a
/// worker or inspecting/cleaning an already existing persistent blob
/// domain.
#[test]
fn blob_memory_only_admission_never_touches_persistent_store() {
    let temp = TempDir::new().expect("private root");
    let root = temp.path().join("blobs");
    std::fs::create_dir(&root).expect("seed blob domain");
    std::fs::write(root.join("sentinel"), b"preserve").expect("seed sentinel");
    let mut h = echo_harness_memory_only(temp.path()).expect("memory-only harness");
    let sink = connect_ready_configured_extension(
        &mut h,
        "blob-test",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    assert_eq!(
        rpc(&mut h, &sink, BlobOp::Available),
        Err(BlobError::Permission)
    );
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            BlobOp::Begin {
                size: tau_proto::BlobSize::new(1).expect("size"),
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
            }
        ),
        Err(BlobError::Permission)
    );
    assert!(h.runtime_io.blobs.is_none());
    assert_eq!(std::fs::read_dir(&root).expect("untouched root").count(), 1);
    assert_eq!(
        std::fs::read(root.join("sentinel")).expect("untouched sentinel"),
        b"preserve"
    );
}

/// UI/remote-style clients do not gain Blob authority; exact session
/// mismatch and oversized payloads fail before creating a store or worker.
#[test]
fn blob_admission_preserves_peer_session_and_frame_boundaries() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let client = connect_test_client(&mut h, "unconfigured", tau_proto::ClientKind::Ui);
    let message = HarnessInputMessage::BlobRequest(request(
        &h,
        BlobOp::Begin {
            size: tau_proto::BlobSize::new(1).expect("size"),
            identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        },
    ));
    h.handle_client_message(&crate::test_connection_id("unconfigured"), message)
        .expect("client request");
    assert!(client.lock().expect("client sink").is_empty());
    assert!(h.runtime_io.blobs.is_none());
    let sink = connect_ready_configured_extension(
        &mut h,
        "blob-test",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    let mut mismatch = request(&h, BlobOp::Available);
    mismatch.expected_session_id = "other-session".parse().expect("session identifier");
    let admission = ExtensionFrameAdmission {
        received_at: Instant::now(),
        session_id: h.session_runtime.current_session_id.clone(),
        session_generation: h.session_runtime.current_session_generation,
    };
    h.handle_blob_request(&crate::test_connection_id("blob-test"), mismatch, admission);
    let frames = sink.lock().expect("response sink");
    assert!(frames.iter().any(|frame| matches!(&frame.frame, HarnessOutputMessage::BlobResult(result) if result.result == Err(BlobError::SessionMismatch))));
    drop(frames);
    sink.lock().expect("response sink").clear();
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            BlobOp::Write {
                upload: "upload".parse().expect("valid upload"),
                offset: 0,
                bytes: vec![0; tau_proto::BLOB_CHUNK_BYTES + 1]
            }
        ),
        Err(BlobError::Invalid)
    );
    assert!(h.runtime_io.blobs.is_none());
    assert!(!temp.path().join("blobs").exists());
}

/// Returning to the same textual session must not revive a deferred operation's
/// old generation authority or create a blob worker.
#[test]
fn blob_stale_admission_generation_cannot_reenter_same_session() {
    let temp = TempDir::new().expect("private root");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let sink = connect_ready_configured_extension(
        &mut h,
        "blob-test",
        "blob-tool",
        tau_proto::ClientKind::Tool,
    );
    let admission = ExtensionFrameAdmission {
        received_at: Instant::now(),
        session_id: h.session_runtime.current_session_id.clone(),
        session_generation: h.session_runtime.current_session_generation,
    };
    let request = request(
        &h,
        BlobOp::Begin {
            size: tau_proto::BlobSize::new(1).expect("size"),
            identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        },
    );
    h.session_runtime.current_session_generation = h
        .session_runtime
        .current_session_generation
        .saturating_next();
    h.handle_blob_request(&crate::test_connection_id("blob-test"), request, admission);
    assert!(sink.lock().expect("response sink").iter().any(|frame| matches!(&frame.frame,
        HarnessOutputMessage::BlobResult(result) if result.result == Err(BlobError::SessionMismatch))));
    assert!(h.runtime_io.blobs.is_none());
    assert!(!temp.path().join("blobs").exists());
}

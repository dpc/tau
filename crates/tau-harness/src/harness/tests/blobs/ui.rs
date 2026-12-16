use std::io::BufReader;
use std::os::unix::net::UnixStream;

use super::*;

/// Exercises the production initial-stdio adapter and ordinary socket adapter
/// with the same Hello and directed RPC, without adding any UI participant.
#[test]
fn ui_blob_upload_uses_existing_initial_and_attached_ingress() {
    for initial in [true, false] {
        let temp = TempDir::new().expect("private root");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let (connection, mut reader) = admitted_ui(&mut h, initial);
        let clients = h.ui_runtime.client_writers.len();
        assert_eq!(
            ui_rpc(&mut h, &connection, &mut reader, BlobOp::Available, true),
            Ok(BlobValue::Done)
        );
        let bytes = b"normalized\nwall of text".to_vec();
        let mut upload = tau_client::BlobUpload::new(bytes.clone()).expect("bounded original");
        while let Some(op) = upload.next_op() {
            upload
                .accept(ui_rpc(&mut h, &connection, &mut reader, op, true).expect("upload RPC"))
                .expect("valid progress");
        }
        let key = upload.descriptor().expect("final descriptor").key.clone();
        let BlobValue::Listed { entries } = ui_rpc(
            &mut h,
            &connection,
            &mut reader,
            BlobOp::List {
                prefix: String::new(),
                limit: 10,
            },
            true,
        )
        .expect("UI whole-store catalog") else {
            panic!("catalog")
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].descriptor.key, key);
        let mut download = tau_client::BlobDownload::new(key);
        while let Some(op) = download.next_op() {
            download
                .accept(ui_rpc(&mut h, &connection, &mut reader, op, true).expect("read RPC"))
                .expect("valid complete read");
        }
        assert_eq!(download.into_bytes().expect("verified and closed"), bytes);
        assert_eq!(h.ui_runtime.client_writers.len(), clients);
        h.handle_client_message(
            &connection,
            HarnessInputMessage::GetCurrentSession(tau_proto::GetCurrentSession {
                request_id: "after-upload".to_owned(),
            }),
        )
        .expect("ordinary UI request");
        assert!(matches!(
            reader.read_message().expect("ordinary UI reply"),
            Some(HarnessOutputMessage::CurrentSessionResult(_))
        ));
        h.handle_disconnect(&connection);
        assert!(
            !h.ui_runtime
                .exact_session_admissions
                .contains_key(&connection)
        );
    }
}

/// Memory-only, stale session generations, wrong session, and oversize chunks
/// fail before blob worker/root access even on an authenticated UI.
#[test]
fn ui_blob_admission_rejects_memory_stale_and_oversize_requests() {
    let temp = TempDir::new().expect("private root");
    let mut h = echo_harness_memory_only(temp.path()).expect("memory-only harness");
    let (connection, mut reader) = admitted_ui(&mut h, true);
    assert_eq!(
        ui_rpc(&mut h, &connection, &mut reader, BlobOp::Available, false),
        Err(BlobError::Permission)
    );
    assert!(h.runtime_io.blobs.is_none());
    assert!(!temp.path().join("blobs").exists());
    h.handle_disconnect(&connection);

    let mut h = quiet_provider_harness(temp.path()).expect("persistent harness");
    let (connection, mut reader) = admitted_ui(&mut h, false);
    h.runtime_io.blob_socket = Some(temp.path().join("stale"));
    assert_eq!(
        ui_rpc(
            &mut h,
            &connection,
            &mut reader,
            BlobOp::List {
                prefix: String::new(),
                limit: 1
            },
            false
        ),
        Err(BlobError::Permission)
    );
    assert_eq!(
        ui_rpc(
            &mut h,
            &connection,
            &mut reader,
            BlobOp::Write {
                upload: "unallocated".parse().expect("upload id"),
                offset: 0,
                bytes: vec![0; tau_proto::BLOB_CHUNK_BYTES + 1],
            },
            false
        ),
        Err(BlobError::Invalid)
    );
    h.session_runtime.current_session_generation = h
        .session_runtime
        .current_session_generation
        .saturating_next();
    assert_eq!(
        ui_rpc(&mut h, &connection, &mut reader, BlobOp::Available, false),
        Err(BlobError::SessionMismatch)
    );
    assert!(h.runtime_io.blobs.is_none());
    assert!(!temp.path().join("blobs").exists());
}

/// Builds the two real ingress adapters, then consumes exact-session admission.
fn admitted_ui(
    h: &mut Harness,
    initial: bool,
) -> (
    tau_proto::ConnectionId,
    tau_proto::HarnessOutputReader<BufReader<UnixStream>>,
) {
    let (server, client) = UnixStream::pair().expect("socket pair");
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let connection = if initial {
        h.accept_initial_ui_io(server.try_clone().expect("reader clone"), server)
            .expect("initial UI admission")
    } else {
        h.accept_client(server).expect("attached UI admission")
    };
    let session = h.session_runtime.current_session_id.clone();
    h.handle_client_message(
        &connection,
        HarnessInputMessage::Hello(tau_proto::Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: tau_proto::PROTOCOL_VERSION,
            client_name: crate::test_extension_name("paste-test"),
            client_kind: tau_proto::ClientKind::Ui,
            expected_session_id: Some(session),
            capabilities: Vec::new(),
        }),
    )
    .expect("Hello admission");
    let mut reader = tau_proto::HarnessOutputReader::new(BufReader::new(client));
    assert!(matches!(
        reader.read_message().expect("Hello reply"),
        Some(HarnessOutputMessage::SessionAccepted(_))
    ));
    assert!(h.is_attached_socket_ui(&connection));
    (connection, reader)
}

/// Runs one request through the UI dispatcher, optionally driving bounded I/O.
fn ui_rpc(
    h: &mut Harness,
    connection: &tau_proto::ConnectionId,
    reader: &mut tau_proto::HarnessOutputReader<BufReader<UnixStream>>,
    op: BlobOp,
    worker: bool,
) -> Result<BlobValue, BlobError> {
    let request = request(h, op);
    h.handle_client_message(connection, HarnessInputMessage::BlobRequest(request))
        .expect("blob request");
    if worker {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline);
            if let Ok(HarnessEvent::Command(command)) =
                h.runtime_io.rx.recv_timeout(Duration::from_millis(50))
            {
                let completed = matches!(command, crate::event::HarnessCommand::BlobCompleted(_));
                h.handle_harness_command(command)
                    .expect("worker completion");
                if completed {
                    break;
                }
            }
        }
    }
    let Some(HarnessOutputMessage::BlobResult(result)) = reader.read_message().expect("blob reply")
    else {
        panic!("directed blob result")
    };
    assert_eq!(result.request_id.as_str(), "blob-test");
    result.result
}

#[test]
#[cfg(target_os = "linux")]
fn sharing_blob_two_roots() -> std::io::Result<()> {
    use tau_proto::{BlobDescriptor, BlobIdentity};

    use crate::blob_store::BlobStore;
    use crate::sharing::{eventually, loopback_pair};
    let tmp = tempfile::tempdir_in("/tmp")?;
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let source = BlobStore::new(&a);
    let data = vec![0xff; 1_200_000];
    let original = BlobDescriptor::from_bytes(
        &data,
        BlobIdentity::metadata(Some("ä.txt".into()), None).expect("valid sharing fixture"),
    )
    .expect("valid sharing fixture");
    source
        .ingest(&original, &data, || true)
        .expect("valid sharing fixture");
    let (producer, consumer) = loopback_pair(&a, &b)?;
    let receiver_socket = consumer.socket.clone();
    let mut h = quiet_provider_harness(&b).expect("receiver");
    h.runtime_io.sharing = Some(consumer);
    let (connection, mut reader) = admitted_ui(&mut h, false);
    let mut run = |op| ui_rpc(&mut h, &connection, &mut reader, op, true);
    assert!(
        matches!(run(BlobOp::List{prefix:String::new(),limit:3}),Ok(BlobValue::Listed{entries}) if entries.is_empty())
    );
    let missing = BlobDescriptor::from_bytes(b"missing", BlobIdentity::LegacyPayload)
        .expect("valid sharing fixture");
    let open = |descriptor: &BlobDescriptor| BlobOp::Open {
        key: descriptor.key.clone(),
        report_missing: true,
    };
    assert_eq!(run(open(&missing)), Err(BlobError::NotFound));
    let BlobValue::Opened { descriptor, read } =
        run(open(&original)).expect("valid sharing fixture")
    else {
        panic!("open")
    };
    assert_eq!(descriptor, original);
    assert!(
        matches!(run(BlobOp::Read{read:read.clone(),offset:50,length:100}),Ok(BlobValue::Chunk{bytes,..}) if bytes==data[50..150])
    );
    run(BlobOp::Close { read }).expect("valid sharing fixture");
    let stat = |descriptor: &BlobDescriptor| BlobOp::Stat {
        key: descriptor.key.clone(),
    };
    let sink = connect_activated_blob_extension(&mut h);
    for identity in [
        BlobIdentity::LegacyPayload,
        BlobIdentity::MetadataV1 {
            filename: None,
            mime_type: Some("text/plain".into()),
        },
    ] {
        let historical =
            BlobDescriptor::from_bytes(b"older", identity).expect("valid sharing fixture");
        source
            .ingest(&historical, b"older", || true)
            .expect("valid sharing fixture");
        assert_eq!(
            rpc(&mut h, &sink, stat(&historical)),
            Ok(BlobValue::Descriptor(historical))
        );
    }
    let socket = producer.socket.clone();
    drop(producer);
    eventually(|| !socket.exists());
    assert_eq!(
        rpc(&mut h, &sink, stat(&original)),
        Ok(BlobValue::Descriptor(original.clone()))
    );
    assert_eq!(
        BlobStore::new(&b)
            .verified_image_bytes(&original, &|| true)
            .expect("valid sharing fixture"),
        data
    );
    h.shutdown().expect("shutdown");
    // Explicit shutdown withdraws the lease even with the harness retained.
    eventually(|| !receiver_socket.exists());
    assert!(h.runtime_io.sharing.is_none());
    Ok(())
}

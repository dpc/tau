use super::*;

/// A server must return the requested metadata, not a valid but substituted
/// metadata/payload tuple; rejection must leave the client state unchanged.
#[test]
fn upload_rejects_valid_server_selected_metadata() {
    let mut upload = BlobUpload::with_metadata(
        b"bytes".to_vec(),
        Some("example.txt".into()),
        Some("text/plain".into()),
    )
    .expect("create named text blob upload");
    upload
        .accept(BlobValue::Upload {
            upload: "id".parse().expect("valid fixture upload id"),
        })
        .expect("accept upload begin response");
    upload
        .accept(BlobValue::Written { next_offset: 5 })
        .expect("accept complete upload chunk response");
    let requested = upload.identity.clone();
    for identity in [
        tau_proto::BlobIdentity::LegacyPayload,
        tau_proto::BlobIdentity::anonymous(),
        tau_proto::BlobIdentity::metadata(Some("other.txt".into()), Some("text/plain".into()))
            .expect("valid alternate filename identity"),
        tau_proto::BlobIdentity::metadata(
            Some("example.txt".into()),
            Some("application/x-test".into()),
        )
        .expect("valid alternate MIME identity"),
    ] {
        let descriptor = BlobDescriptor::from_bytes(b"bytes", identity)
            .expect("construct descriptor with mismatched identity");
        assert_eq!(
            upload.accept(BlobValue::Descriptor(descriptor)),
            Err(BlobError::Integrity)
        );
        assert!(matches!(upload.next_op(), Some(BlobOp::Finalize { .. })));
    }
    upload
        .accept(BlobValue::Descriptor(
            BlobDescriptor::from_bytes(b"bytes", requested)
                .expect("construct descriptor with requested identity"),
        ))
        .expect("accept descriptor with requested identity");
    assert!(upload.next_op().is_none());
}

/// Rejections at every upload stage preserve the pending client operation.
#[test]
fn rejected_responses_do_not_advance_upload() {
    let mut upload = BlobUpload::new(b"original".to_vec()).expect("bounded original");
    let before = upload.next_op();
    assert_eq!(upload.accept(BlobValue::Done), Err(BlobError::Invalid));
    assert_eq!(upload.next_op(), before);
    // Malformed transfer identities are rejected before entering the state
    // machine.
    assert!(BlobUploadId::parse("../upload").is_err());
    upload
        .accept(BlobValue::Upload {
            upload: "upload".parse().expect("valid upload"),
        })
        .expect("begin response");
    let before = upload.next_op();
    for value in [
        BlobValue::Done,
        BlobValue::Written { next_offset: 7 },
        BlobValue::Written { next_offset: 9 },
    ] {
        assert_eq!(upload.accept(value), Err(BlobError::Invalid));
        assert_eq!(upload.next_op(), before);
    }
    upload
        .accept(BlobValue::Written { next_offset: 8 })
        .expect("chunk response");
    let before = upload.next_op();
    let descriptor = BlobDescriptor::from_bytes(b"original", upload.identity.clone())
        .expect("bounded descriptor");
    let mut wrong_size = descriptor.clone();
    wrong_size.size = tau_proto::BlobSize::new(7).expect("bounded size");
    let wrong_key = BlobDescriptor::from_bytes(b"altered!", upload.identity.clone())
        .expect("bounded descriptor for different bytes of the same length");
    for invalid in [wrong_size, wrong_key] {
        assert_eq!(
            upload.accept(BlobValue::Descriptor(invalid)),
            Err(BlobError::Integrity)
        );
        assert_eq!(upload.next_op(), before);
        assert!(upload.descriptor().is_none());
    }
    assert_eq!(upload.accept(BlobValue::Done), Err(BlobError::Invalid));
    assert_eq!(upload.next_op(), before);
    upload
        .accept(BlobValue::Descriptor(descriptor.clone()))
        .expect("final response");
    assert_eq!(upload.descriptor(), Some(&descriptor));
    assert!(upload.next_op().is_none());
}

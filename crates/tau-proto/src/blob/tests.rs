use super::*;

/// UI listing bounds cannot become arbitrary filesystem prefixes or unbounded
/// pages.
#[test]
fn listing_prefix_and_page_bounds_are_closed() {
    for prefix in ["", "b", "abc012"] {
        assert!(blob_prefix_valid(prefix));
    }
    for prefix in ["../", "BLAKE3:", "blake3:G", "blake3:a/../"] {
        assert!(!blob_prefix_valid(prefix));
    }
    for (limit, valid) in [(0, false), (1, true), (10, true), (11, false)] {
        let request = BlobRequest {
            request_id: "list".parse().expect("valid request"),
            expected_session_id: "session".parse().expect("valid session"),
            op: BlobOp::List {
                prefix: "".into(),
                limit,
            },
        };
        assert_eq!(request.is_bounded(), valid);
        assert!(!format!("{request:?}").contains("prefix"));
    }
}

/// Semantic identities and immutable descriptors reject malformed wire values
/// during decoding, before any producer or storage state can accept them.
#[test]
fn blob_identity_and_descriptor_decode_is_checked() {
    assert!(
        serde_json::from_value::<BlobOp>(
            serde_json::json!({"op": "begin", "size": BLOB_MAX_BYTES + 1})
        )
        .is_err()
    );
    for text in ["", "../data", "spaces forbidden"] {
        let json = serde_json::to_string(text).expect("JSON string");
        assert!(serde_json::from_str::<BlobRequestId>(&json).is_err());
        assert!(serde_json::from_str::<BlobUploadId>(&json).is_err());
        assert!(serde_json::from_str::<BlobReadId>(&json).is_err());
    }
    let key = "a".repeat(24);
    for value in [
        serde_json::json!({"key": "../data", "size": 0}),
        serde_json::json!({"key": key, "size": BLOB_MAX_BYTES + 1}),
    ] {
        assert!(serde_json::from_value::<BlobDescriptor>(value).is_err());
    }
    let descriptor = BlobDescriptor::new(BlobKey::parse(key).expect("valid key"), BLOB_MAX_BYTES)
        .expect("inclusive limit");
    let json = serde_json::to_value(&descriptor).expect("descriptor JSON");
    assert_eq!(
        serde_json::from_value::<BlobDescriptor>(json).expect("valid descriptor"),
        descriptor
    );
}

/// Digest spelling is canonical and cannot become an arbitrary filesystem path.
#[test]
fn keys_and_operation_bounds_are_canonical() {
    assert!(blob_digest(&"a".repeat(24)).is_some());
    for key in ["../data", "blake3:abc", &"A".repeat(24)] {
        assert!(blob_digest(key).is_none());
    }
    let mut request = BlobRequest {
        request_id: "one".parse().expect("valid request"),
        expected_session_id: "session".parse().expect("valid session"),
        op: BlobOp::Write {
            upload: "upload".parse().expect("valid upload"),
            offset: 0,
            bytes: vec![0; BLOB_CHUNK_BYTES],
        },
    };
    assert!(request.is_bounded());
    if let BlobOp::Write { bytes, .. } = &mut request.op {
        bytes.push(0);
    }
    assert!(!request.is_bounded());
    request.op = BlobOp::Read {
        read: "read".parse().expect("valid read"),
        offset: 0,
        length: BLOB_CHUNK_BYTES as u32,
    };
    assert!(request.is_bounded());
    assert!(BlobRequestId::parse("x".repeat(129)).is_err());
}

/// Markdown references and plain UI locators resolve to the same identity as
/// bare keys, while malformed markup and unrelated URI schemes stay invalid.
#[test]
fn blob_references_round_trip_and_accept_bare_keys() {
    let key = BlobKey::parse("a".repeat(24)).expect("canonical blob key");
    let reference = blob_reference(&key);
    assert_eq!(reference, format!("<tau-blob:{key}>"));
    let uri = blob_uri(&key);
    assert_eq!(uri, format!("tau-blob:{key}"));
    for text in [key.as_str(), &uri, &reference] {
        assert_eq!(parse_blob_reference(text).expect("accepted spelling"), key);
        let input: BlobReference =
            serde_json::from_value(serde_json::json!(text)).expect("tool argument");
        assert_eq!(input.key(), &key);
        assert_eq!(
            serde_json::to_value(&input).expect("serialize canonical input"),
            serde_json::json!(key)
        );
        let cbor = crate::CborValue::Text(text.to_owned());
        let decoded: BlobReference = cbor.deserialized().expect("CBOR tool argument");
        assert_eq!(decoded.into_key(), key);
        // Forgiving tool input must not widen durable identity decoding.
        assert_eq!(
            serde_json::from_value::<BlobKey>(serde_json::json!(text)).is_ok(),
            text == key.as_str()
        );
    }
    for invalid in [
        format!("tau-blob:{key}>"),
        format!("tau-blob:<{key}>"),
        format!("<{key}>"),
        format!(" tau-blob:{key}"),
        format!("tau-blob:{key}/path"),
        format!("<tau-data:{key}>"),
        format!("tau-artifact:{key}"),
        format!("<tau-artifact:{key}>"),
        format!("<tau-blob:{key}"),
        format!("<tau-blob:{key}>>"),
        format!("tau-blob:{key}?query"),
        format!("tau-blob:{key}#fragment"),
        format!("{key} "),
        format!("tau-blob:{}", "a".repeat(64)),
    ] {
        assert!(parse_blob_reference(&invalid).is_err(), "{invalid}");
        assert!(
            serde_json::from_value::<BlobReference>(serde_json::json!(invalid)).is_err(),
            "{invalid}"
        );
    }
    for invalid in [
        serde_json::Value::Null,
        serde_json::json!(123),
        serde_json::json!({}),
    ] {
        assert!(serde_json::from_value::<BlobReference>(invalid).is_err());
    }
}

/// Deprecated keys fail at both public reference and typed wire boundaries,
/// rather than silently discarding digest bits.
#[test]
fn blob_keys_reject_deprecated_and_malformed_spellings() {
    for invalid in [
        "a".repeat(23),
        "a".repeat(25),
        "a".repeat(64),
        "A".repeat(24),
        format!("blake3:{}", "a".repeat(64)),
    ] {
        assert!(BlobKey::parse(&invalid).is_err());
        assert!(parse_blob_reference(&invalid).is_err());
        assert!(parse_blob_reference(&format!("<tau-blob:{invalid}>")).is_err());
        assert!(serde_json::from_value::<BlobKey>(serde_json::json!(invalid)).is_err());
    }
}

/// The complete CBOR frame limit is inclusive and independent of raw chunk
/// limits, so neither direction can accidentally consume the client's cap.
#[test]
fn encoded_frame_bound_is_exact_and_bidirectional() {
    let exact = vec![0; BLOB_FRAME_BYTES - 5];
    assert!(blob_frame_fits(&serde_bytes::Bytes::new(&exact)));
    let above = vec![0; BLOB_FRAME_BYTES - 4];
    assert!(!blob_frame_fits(&serde_bytes::Bytes::new(&above)));
    let request = crate::HarnessInputMessage::BlobRequest(BlobRequest {
        request_id: "request".parse().expect("valid request"),
        expected_session_id: "session".parse().expect("valid session"),
        op: BlobOp::Write {
            upload: "upload".parse().expect("valid upload"),
            offset: 0,
            bytes: vec![0xff; BLOB_CHUNK_BYTES],
        },
    });
    let response = crate::HarnessOutputMessage::BlobResult(Box::new(BlobResult {
        request_id: "request".parse().expect("valid request"),
        result: Ok(BlobValue::Chunk {
            offset: 0,
            bytes: vec![0xff; BLOB_CHUNK_BYTES],
            eof: false,
        }),
    }));
    assert!(blob_frame_fits(&request));
    assert!(blob_frame_fits(&response));
    assert!(!format!("{request:?}").contains("255"));
    assert!(!format!("{response:?}").contains("255"));
}

use super::*;

/// Explicit consumers can read larger originals, while image/clipboard users of
/// the legacy constructor reject descriptors before allocating any chunk
/// buffer.
#[test]
fn explicit_download_limit_preserves_legacy_consumers() {
    let key = BlobKey::from_digest(&"a".repeat(64)).expect("fixture key");
    let value = BlobValue::Opened {
        read: "read".parse().expect("fixture read ID"),
        descriptor: BlobDescriptor::new(key.clone(), 32 * 1024 * 1024).expect("fixture descriptor"),
    };
    assert!(
        BlobDownload::new(key.clone())
            .accept(value.clone())
            .is_err()
    );
    let mut download = BlobDownload::with_max_bytes(
        key.clone(),
        BlobSize::new(32 * 1024 * 1024).expect("consumer limit"),
    );
    download
        .accept(value.clone())
        .expect("accept exact-size descriptor");
    assert!(download.bytes.is_empty());
    let mut too_small = BlobDownload::with_max_bytes(
        key,
        BlobSize::new(32 * 1024 * 1024 - 1).expect("smaller consumer limit"),
    );
    assert!(too_small.accept(value).is_err());
    assert!(too_small.bytes.is_empty());
    assert!(too_small.close_op().is_some());
}

/// Corrupted originals must never become usable output, even when length and
/// chunk framing are otherwise valid; a best-effort close remains available.
#[test]
fn corrupt_original_is_not_exposed() {
    let key = BlobKey::from_digest(blake3::hash(b"good").to_hex().as_str()).expect("valid key");
    let mut download = BlobDownload::new(key.clone());
    download
        .accept(BlobValue::Opened {
            read: "read".parse().expect("valid read"),
            descriptor: BlobDescriptor::new(key, 4).expect("valid descriptor"),
        })
        .expect("open response");
    assert_eq!(
        download.accept(BlobValue::Chunk {
            offset: 0,
            bytes: b"evil".to_vec(),
            eof: true
        }),
        Err(BlobError::Integrity)
    );
    assert!(download.close_op().is_some());
    assert_eq!(download.into_bytes(), Err(BlobError::Invalid));
}

/// Download range validation rejects out-of-order, oversized, and false-EOF
/// responses before they can make a completed original available.
#[test]
fn incorrect_range_and_eof_are_rejected() {
    let key = BlobKey::from_digest(blake3::hash(b"good").to_hex().as_str()).expect("valid key");
    let mut download = BlobDownload::new(key.clone());
    download
        .accept(BlobValue::Opened {
            read: "read".parse().expect("valid read"),
            descriptor: BlobDescriptor::new(key, 4).expect("valid descriptor"),
        })
        .expect("open response");
    for value in [
        BlobValue::Chunk {
            offset: 1,
            bytes: b"good".to_vec(),
            eof: true,
        },
        BlobValue::Chunk {
            offset: 0,
            bytes: b"good".to_vec(),
            eof: false,
        },
        BlobValue::Chunk {
            offset: 0,
            bytes: Vec::new(),
            eof: false,
        },
        BlobValue::Chunk {
            offset: 0,
            bytes: b"good-extra".to_vec(),
            eof: true,
        },
    ] {
        assert_eq!(download.accept(value), Err(BlobError::Integrity));
    }
    download
        .accept(BlobValue::Chunk {
            offset: 0,
            bytes: b"good".to_vec(),
            eof: true,
        })
        .expect("valid original chunk");
    download.accept(BlobValue::Done).expect("close response");
    assert_eq!(download.into_bytes().expect("verified bytes"), b"good");
}

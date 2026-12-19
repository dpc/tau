//! Compatibility tests use pre-migration disk layouts, not a second store.

use super::*;

/// Existing full-digest object paths remain readable without renaming bytes.
#[test]
fn historical_full_digest_objects_and_new_objects_survive_restart() {
    let root = tempfile::tempdir().expect("root");
    let mut store = BlobStore::new(root.path());
    let bytes = b"pre-migration bytes";
    let full = blake3::hash(bytes).to_hex();
    let short = BlobKey::from_digest(full.as_str()).expect("short");
    let object = store.root.join("blake3").join(full.as_str());
    private_dir(&object).expect("legacy object");
    write_synced(&object.join("data"), bytes).expect("original");
    write_json(
        &object.join("meta.json"),
        &serde_json::json!({"version": 1, "size": bytes.len(), "last_put_at": 1}),
    )
    .expect("legacy metadata");
    let mut download = tau_client::BlobDownload::new(short.clone());
    while let Some(op) = download.next_op() {
        download
            .accept(store.execute("owner", "connection", op, 2).expect("read"))
            .expect("verify");
    }
    assert_eq!(download.into_bytes().expect("original"), bytes);
    let (_, descriptor) = tests::put(&mut store, "owner", "connection", bytes, 3);
    assert_ne!(descriptor.key, short);
    drop(store);
    let restarted = BlobStore::new(root.path());
    let BlobValue::Listed { entries } = restarted.list("", 10, || true).expect("list") else {
        panic!("list");
    };
    assert_eq!(entries[0].descriptor, descriptor);
    assert_eq!(entries[1].descriptor.key, short);
    assert_eq!(entries[0].last_put_at, 3);
    assert!(!object.join("meta.cbor").exists());
    assert!(object.join("meta.json").exists());
    restarted
        .cleanup(None, 100)
        .expect("convert during cleanup");
    assert!(object.join("meta.cbor").exists());
    assert!(!object.join("meta.json").exists());
    assert_eq!(restarted.metadata(&short).expect("age").last_put_at, 1);
    for prefix in ["b", "0", "f"] {
        let BlobValue::Listed { entries } =
            restarted.list(prefix, 10, || true).expect("hex prefix")
        else {
            panic!("list");
        };
        assert_eq!(
            entries.len(),
            usize::from(short.as_str().starts_with(prefix))
                + usize::from(descriptor.key.as_str().starts_with(prefix))
        );
    }
}

/// Legacy completed receipts are unreadable by Finalize, regardless of key
/// format. Cleanup removes valid expired receipts and preserves malformed ones.
#[test]
fn legacy_completed_receipts_are_only_read_by_cleanup() {
    let root = tempfile::tempdir().expect("root");
    let mut store = BlobStore::new(root.path());
    let bytes = b"historical original";
    let (_, descriptor) = tests::put(&mut store, "owner", "connection", bytes, 1);
    let operations = store.root.join("operations");
    let short_id = BlobUploadId::parse(new_id()).expect("short receipt ID");
    let full_id = BlobUploadId::parse(new_id()).expect("full receipt ID");
    let short = operations.join(short_id.as_str());
    let full = operations.join(full_id.as_str());
    let mut receipt = serde_json::json!({
        "version": 1, "owner": "owner", "descriptor": descriptor,
        "put_at": 1, "expires_at": 10, "complete": true,
    });
    private_dir(&short).expect("short receipt directory");
    write_json(&short.join("receipt.json"), &receipt).expect("short receipt");
    receipt["descriptor"]["key"] =
        serde_json::json!(format!("blake3:{}", blake3::hash(bytes).to_hex()));
    private_dir(&full).expect("full receipt directory");
    write_json(&full.join("receipt.json"), &receipt).expect("full receipt");
    drop(store);
    let mut restarted = BlobStore::new(root.path());
    for id in [&short_id, &full_id] {
        assert_eq!(
            restarted.finalize("owner", "connection", id, 2),
            Err(BlobError::Unavailable)
        );
    }
    assert_eq!(restarted.cleanup(None, 10), Err(BlobError::Integrity));
    assert!(!short.exists());
    assert_eq!(
        read_json::<serde_json::Value>(&full.join("receipt.json")).expect("unchanged receipt"),
        receipt
    );
    assert_eq!(
        restarted
            .descriptor(&descriptor.key)
            .expect("original still accessible"),
        descriptor
    );
}

/// A simulated collision must fail reads and new publication without touching
/// either object; ordinary/protected aliases of one full digest are not a
/// clash.
#[test]
fn short_identity_collision_never_selects_or_overwrites_an_object() {
    let root = tempfile::tempdir().expect("root");
    let mut store = BlobStore::new(root.path());
    let bytes = b"immutable";
    let (_, descriptor) = tests::put(&mut store, "owner", "connection", bytes, 1);
    store
        .protect_transcript_object(&descriptor)
        .expect("same-digest alias");
    assert!(store.descriptor(&descriptor.key).is_ok());
    let full = descriptor.identity.digest(bytes).to_hex();
    let different = format!("{}{}", descriptor.key, "0".repeat(40));
    assert_ne!(different, full.as_str());
    let collision = store.root.join("transcript-objects").join(&different);
    private_dir(&collision).expect("simulated collision");
    write_synced(&collision.join("data"), b"other").expect("other bytes");
    assert_eq!(store.descriptor(&descriptor.key), Err(BlobError::Integrity));
    assert_eq!(store.list("", 10, || true), Err(BlobError::Integrity));
    let mut upload = tau_client::BlobUpload::new(bytes.to_vec()).expect("upload");
    while let Some(op) = upload.next_op() {
        match store.execute("owner", "second", op.clone(), 20) {
            Ok(value) => upload.accept(value).expect("upload progress"),
            Err(error) => {
                assert_eq!(error, BlobError::Integrity);
                assert!(matches!(op, BlobOp::Finalize { .. }));
                assert_eq!(
                    store.execute("owner", "second", op, 21),
                    Err(BlobError::Unavailable)
                );
                break;
            }
        }
    }
    assert!(upload.descriptor().is_none());
    assert_eq!(
        Metadata::read(
            &store.root.join("blake3").join(full.as_str()),
            Access::ReadOnly
        )
        .expect("unchanged age")
        .last_put_at,
        1
    );
    assert_eq!(
        read_bounded(&collision.join("data")).expect("other intact"),
        b"other"
    );
    assert_eq!(
        read_bounded(&store.root.join("blake3").join(full.as_str()).join("data"))
            .expect("original intact"),
        bytes
    );
}

/// Failed conversion cannot lose the only record or renew a put's age.
#[test]
fn interrupted_conversion_preserves_age_until_a_successful_retry() -> Result<(), BlobError> {
    let root = tempfile::tempdir().expect("root");
    let mut store = BlobStore::new(root.path());
    let (_, descriptor) = tests::put(&mut store, "owner", "connection", b"retry", 3);
    let object = store.object_directory(&store.storage_digest(&descriptor.key)?)?;
    let legacy = object.join("meta.json");
    let current = object.join("meta.cbor");
    let obstacle = object.join(".metadata-next");
    fs::remove_file(&current).expect("old layout");
    let mut metadata = serde_json::json!({
        "version": 2, "size": 5, "last_put_at": 3, "identity": descriptor.identity,
    });
    write_json(&legacy, &metadata)?;
    assert_eq!(store.cleanup(None, 100), Err(BlobError::Integrity));
    assert!(!current.exists());
    metadata["version"] = 3.into();
    let original = serde_json::to_vec(&metadata).expect("valid metadata");
    fs::write(&legacy, &original).expect("old layout");
    fs::create_dir(&obstacle).expect("block publication");
    assert_eq!(store.cleanup(None, 100), Err(BlobError::Io));
    assert_eq!(fs::read(&legacy).expect("unchanged"), original);
    assert!(!current.exists());
    assert_eq!(store.metadata(&descriptor.key)?.last_put_at, 3);
    fs::remove_dir(&obstacle).expect("allow retry");
    let (_, renewed) = tests::put(&mut store, "owner", "connection", b"retry", 7);
    assert_eq!(renewed, descriptor);
    assert_eq!(store.metadata(&descriptor.key)?.last_put_at, 7);
    assert!(!legacy.exists());
    assert!(current.is_file());
    Ok(())
}

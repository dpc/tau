use std::collections::HashSet;

use super::*;

#[test]
fn expired_legacy_array_metadata_is_preserved_without_migration() {
    let temp = tempfile::tempdir().expect("state");
    let store = BlobStore::new(temp.path());
    let bytes = b"bytes";
    let digest = StorageDigest::from_hash(blake3::hash(bytes));
    let object = store.root.join("blake3").join(digest.as_hex());
    private_dir(&object).expect("legacy object");
    let data = object.join("data");
    fs::write(&data, bytes).expect("original");
    let json_path = object.join("meta.json");
    let json = br#" [1,5,0,"LegacyPayload"]"#;
    fs::write(&json_path, json).expect("positional legacy metadata");

    let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 100);
    assert_eq!(report.result(), Err(BlobError::Integrity));
    assert_eq!(report.objects, 1);
    assert_eq!(fs::read(&json_path).expect("retained JSON"), json);
    assert!(!object.join("meta.cbor").exists());
    assert_eq!(fs::read(&data).expect("retained original"), bytes);
}

#[test]
fn cleanup_validates_alias_when_ordinary_object_is_outside_scan() {
    let temp = tempfile::tempdir().expect("state");
    let store = BlobStore::new(temp.path());
    let ordinary = store.root.join("blake3");
    let mut metadata = Metadata {
        version: 0,
        size: 1,
        last_put_at: 100,
        identity: tau_proto::BlobIdentity::LegacyPayload,
    };
    let fresh = encode_record(&metadata, 4096).expect("fresh record");
    for index in 0..=CLEANUP_LIMIT {
        let digest = StorageDigest::from_hash(blake3::hash(&index.to_le_bytes()));
        let directory = ordinary.join(digest.as_hex());
        private_dir(&directory).expect("ordinary entry");
        fs::write(directory.join("meta.cbor"), &fresh).expect("fresh metadata");
    }
    // Observe the directory's order rather than assuming that creation order
    // determines which entry the bounded scan leaves out.
    let omitted = fs::read_dir(&ordinary)
        .expect("ordinary catalog")
        .nth(CLEANUP_LIMIT)
        .expect("entry outside scan")
        .expect("directory entry");
    metadata.last_put_at = 1;
    metadata.publish(&omitted.path()).expect("expired metadata");

    let alias = store
        .root
        .join("transcript-objects")
        .join(omitted.file_name());
    private_dir(&alias).expect("unrooted protected alias");
    let record = alias.join("meta.cbor");
    let malformed = b"not a CBOR map";
    fs::write(&record, malformed).expect("corrupt alias record");

    let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 100);
    assert_eq!(report.result(), Err(BlobError::Integrity));
    assert_eq!(report.objects, 1);
    assert_eq!(fs::read(&record).expect("retained alias record"), malformed);
    assert!(
        omitted.path().is_dir(),
        "ordinary entry must remain outside scan"
    );
}

#[test]
fn recovery_syncs_all_detach_sources_before_draining_staging() {
    let temp = tempfile::tempdir().expect("state");
    let store = BlobStore::new(temp.path());
    let _lock = store.lock(true).expect("lock");
    let cleanup = store.root.join(".cleanup");
    let staged = cleanup.join(new_id());
    fs::create_dir(&staged).expect("stage");
    let sentinel = staged.join("sentinel");
    fs::write(&sentinel, b"pending").expect("seed");
    let objects = store.root.join("transcript-objects");
    let roots = store.root.join("transcript-roots");
    let operations = store.root.join("operations");
    for path in [&objects, &roots, &operations] {
        fs::create_dir(path).expect("source");
    }

    let check_failure = |failed: &Path| {
        let mut report = BlobCleanupReport::default();
        let result = store.recover_detaches(&mut report, |path| {
            if path == failed {
                return Err(BlobError::Io);
            }
            sync_dir(path)
        });
        assert!(matches!(result, Err(BlobError::Io)));
        assert_eq!(report.has_findings(), failed == roots);
    };
    for failed in [&objects, &roots] {
        check_failure(failed);
        assert!(sentinel.is_file());
    }

    let mut pending = HashSet::from([
        objects.clone(),
        roots.clone(),
        operations,
        store.root.join("blake3"),
    ]);
    let mut destination_synced = false;
    store
        .recover_detaches(&mut BlobCleanupReport::default(), |path| {
            if !destination_synced {
                assert!(sentinel.is_file());
                if path == cleanup {
                    assert!(pending.is_empty(), "unsynced sources: {pending:?}");
                    destination_synced = true;
                } else {
                    pending.remove(path);
                }
            }
            sync_dir(path)
        })
        .expect("retry");
    assert!(destination_synced);
    assert!(!staged.try_exists().expect("check staging"));

    // Empty staging doesn't prove that a visible owner release is durable.
    check_failure(&objects);
    check_failure(&roots);
}

#[test]
fn recovery_leaves_missing_optional_parents_absent() {
    let temp = tempfile::tempdir().expect("state");
    let store = BlobStore::new(temp.path());
    let _lock = store.lock(true).expect("lock");
    let staged = store.root.join(".cleanup").join(new_id());
    fs::create_dir(&staged).expect("stage");
    store
        .recover_detaches(&mut BlobCleanupReport::default(), sync_dir)
        .expect("recover");
    assert!(!staged.try_exists().expect("check staging"));
    for name in ["operations", "transcript-objects", "transcript-roots"] {
        assert!(!store.root.join(name).try_exists().expect("check parent"));
    }
}

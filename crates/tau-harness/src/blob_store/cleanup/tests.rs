use std::collections::HashSet;

use super::*;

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

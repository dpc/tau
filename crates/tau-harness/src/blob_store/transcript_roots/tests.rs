use std::io::Write as _;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::*;
use crate::blob_store::tests::put;

/// Creates only the live-directory prerequisite; no canonical refs exist yet.
fn owner(store: &BlobStore, name: &str) -> AgentId {
    let id = AgentId::parse(name).expect("owner");
    fs::create_dir_all(
        store
            .root
            .parent()
            .expect("state")
            .join("agents")
            .join(name),
    )
    .expect("live agent directory");
    id
}

/// Returns the fixture's canonical per-transcript manifest path.
fn manifest(store: &BlobStore, id: &AgentId) -> PathBuf {
    store
        .root
        .join("transcript-roots")
        .join(id.as_str())
        .join("roots.cbor")
}

/// Legacy and new roots survive restart, preserve all historical additions,
/// and never renew age.
#[test]
fn roots_are_a_durable_union_without_age_renewal() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "history");
    let (_, first) = put(&mut store, "tool", "connection", b"old branch", 1);
    let (_, second) = put(&mut store, "tool", "connection", b"replacement window", 2);
    let (_, textual) = put(&mut store, "tool", "connection", b"textual link", 3);
    store
        .retain_transcript_blob(&id, &first)
        .expect("initial root");
    let path = manifest(&store, &id);
    let json = path.with_extension("json");
    fs::remove_file(&path).expect("pre-upgrade layout");
    write_json(
        &json,
        &serde_json::json!({
            "version": 1, "agent_id": id, "artifacts": {(first.key.as_str()): first.size},
        }),
    )
    .expect("old root");
    store
        .retain_transcript_blob(&id, &second)
        .expect("convert and extend");
    assert!(!json.exists());
    // A retry after publication but before JSON retirement must use CBOR.
    fs::write(&json, b"stale").expect("leftover JSON");
    store
        .retain_transcript_blob(&id, &first)
        .expect("durable protection");
    assert!(!json.exists());
    let roots = read_roots(
        manifest(&store, &id).parent().expect("owner"),
        &id,
        Access::ReadOnly,
    )
    .expect("roots");
    assert_eq!(roots.blobs.len(), 2);
    assert_eq!(store.metadata(&first.key).expect("metadata").last_put_at, 1);
    drop(store);
    let restarted = BlobStore::new(temp.path());
    restarted
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("root-aware cleanup");
    assert!(restarted.descriptor(&first.key).is_ok());
    assert!(restarted.descriptor(&second.key).is_ok());
    assert_eq!(
        restarted.descriptor(&textual.key),
        Err(BlobError::Unavailable)
    );
}

/// A stopped pre-rename store moves as a unit, preserving keys and live roots.
#[test]
fn moved_v1_store_preserves_originals_and_retention_roots() {
    let temp = tempfile::tempdir().expect("state");
    let old_root = temp.path().join("artifacts");
    let mut old = BlobStore::new(temp.path());
    old.root = old_root.clone();
    let id = owner(&old, "history");
    let bytes = b"retained original";
    let (upload, descriptor) = put(&mut old, "tool", "conn", bytes, 1);
    let (_, unrooted) = put(&mut old, "tool", "conn", b"expired", 1);
    old.retain_transcript_blob(&id, &descriptor)
        .expect("retain");
    // Literal pre-rename schema; a round trip through current serde would not
    // catch drift.
    let path = manifest(&old, &id);
    fs::remove_file(&path).expect("pre-upgrade layout");
    fs::write(
        path.with_extension("json"),
        format!(
            r#"{{"version":1,"agent_id":"history","artifacts":{{"{}":{}}}}}"#,
            descriptor.key,
            bytes.len()
        ),
    )
    .expect("old manifest");
    drop(old);

    fs::rename(&old_root, temp.path().join("blobs")).expect("move offline store");
    let mut store = BlobStore::new(temp.path());
    assert_eq!(
        store.finalize("tool", "conn", &upload, 2),
        Err(BlobError::Unavailable)
    );
    store
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("retention pass");
    assert!(manifest(&store, &id).exists());
    assert!(!manifest(&store, &id).with_extension("json").exists());
    assert_eq!(store.descriptor(&unrooted.key), Err(BlobError::Unavailable));
    assert_eq!(
        store
            .retain_transcript_blob(&id, &descriptor)
            .expect("read retained bytes"),
        bytes
    );
    assert!(!old_root.exists());
}

/// One owner's removal cannot release a shared object's other transcript owner.
#[test]
fn shared_bytes_remain_until_all_transcript_roots_are_released() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let first = owner(&store, "first");
    let second = owner(&store, "second");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"same pixels", 1);
    for id in [&first, &second] {
        store.retain_transcript_blob(id, &descriptor).expect("root");
    }
    // Storage-only primitive: production calls it only after durable deletion.
    store.release_deleted_transcript(&first).expect("release");
    store
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("cleanup");
    assert!(store.descriptor(&descriptor.key).is_ok());
    store.release_deleted_transcript(&second).expect("release");
    store
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("cleanup");
    assert_eq!(
        store.descriptor(&descriptor.key),
        Err(BlobError::Unavailable)
    );
}

/// A failed append or final sync may leak protection, but never promises
/// success.
#[test]
fn interrupted_publication_and_retry_preserve_orphan_protection() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "interrupted");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
    assert_eq!(
        store.retain_transcript_blob_with(&id, &descriptor, |_| Err(BlobError::Io)),
        Err(BlobError::Io)
    );
    drop(store);
    let restarted = BlobStore::new(temp.path());
    restarted
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("orphan remains rooted");
    assert_eq!(
        restarted
            .retain_transcript_blob(&id, &descriptor)
            .expect("retry establishes all syncs"),
        b"prepared"
    );
    // No journal append follows; root remains intentionally conservative.
    restarted
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("failed append cannot unpin");
    assert!(restarted.descriptor(&descriptor.key).is_ok());
}

/// Descriptor equality and full digest verification precede root publication.
#[test]
fn missing_corrupt_and_wrong_size_objects_cannot_acquire_roots() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "invalid");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"image", 1);
    let wrong = BlobDescriptor::new(descriptor.key.clone(), 2).expect("descriptor");
    assert_eq!(
        store.retain_transcript_blob(&id, &wrong),
        Err(BlobError::Integrity)
    );
    let data = store
        .root
        .join("blake3")
        .join(
            store
                .storage_digest(&descriptor.key)
                .expect("storage digest")
                .as_hex(),
        )
        .join("data");
    fs::write(&data, b"other").expect("same-size corruption");
    assert_eq!(
        store.retain_transcript_blob(&id, &descriptor),
        Err(BlobError::Integrity)
    );
    fs::remove_file(data).expect("missing object");
    assert_eq!(
        store.retain_transcript_blob(&id, &descriptor),
        Err(BlobError::Unavailable)
    );
    assert!(!manifest(&store, &id).exists());
}

/// Corrupt or incomplete authority cannot turn any rooted object into GC input.
#[test]
fn malformed_missing_and_duplicate_root_metadata_fail_closed() {
    for damage in [
        "missing",
        "corrupt",
        "trailing",
        "symlink",
        "version",
        "owner",
        "duplicate",
        "oversized",
    ] {
        let temp = tempfile::tempdir().expect("state");
        let mut store = BlobStore::new(temp.path());
        let id = owner(&store, "protected");
        let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
        store
            .retain_transcript_blob(&id, &descriptor)
            .expect("root");
        let path = manifest(&store, &id);
        match damage {
            "missing" => fs::remove_file(&path).expect("remove"),
            "trailing" => OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("manifest")
                .write_all(&[0])
                .expect("extra item"),
            "symlink" => {
                fs::remove_file(&path).expect("remove");
                symlink("absent", &path).expect("dangling");
            }
            "corrupt" => fs::write(&path, b"broken").expect("corrupt"),
            "oversized" => File::options()
                .write(true)
                .open(&path)
                .expect("manifest")
                .set_len(MANIFEST_MAX_BYTES + 1)
                .expect("oversize"),
            "duplicate" => {
                let mut value = ciborium::Value::serialized(
                    &read_roots(path.parent().expect("owner"), &id, Access::ReadOnly)
                        .expect("roots"),
                )
                .expect("value");
                let fields = value.as_map_mut().expect("fields");
                let blobs = fields
                    .iter_mut()
                    .find(|(key, _)| key.as_text() == Some("artifacts"))
                    .expect("artifacts")
                    .1
                    .as_map_mut()
                    .expect("keys");
                blobs.push(blobs[0].clone());
                replace_record(&path, &value, MANIFEST_MAX_BYTES).expect("duplicate keys");
            }
            field => {
                let mut roots = read_roots(path.parent().expect("owner"), &id, Access::ReadOnly)
                    .expect("roots");
                if field == "version" {
                    roots.version = 1;
                } else {
                    roots.agent_id = AgentId::parse("different").expect("owner");
                }
                replace_record(&path, &roots, MANIFEST_MAX_BYTES).expect("replace");
            }
        }
        if damage != "missing" {
            write_json(
                &path.with_extension("json"),
                &serde_json::json!({
                    "version": 1, "agent_id": id, "artifacts": {},
                }),
            )
            .expect("stale JSON must never authorize deletion");
        }
        // Earlier receipt skips must not mask the later fail-closed root error.
        let operation = store.root.join("operations").join(new_id());
        private_dir(&operation).expect("operation directory");
        fs::write(operation.join("receipt.json"), b"{").expect("corrupt receipt");
        let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 100);
        assert!(report.result().is_err(), "{damage}");
        assert_eq!(
            report.to_string(),
            "shared blob cleanup stopped before object deletion: transcript retention metadata could not be verified; skipped transfer bookkeeping: 1",
            "{damage}"
        );
        assert!(store.descriptor(&descriptor.key).is_ok(), "{damage}");
    }
}

/// The registry marker detects whole-directory loss; scan exhaustion is not
/// empty.
#[test]
fn missing_registry_and_exhausted_scan_preserve_objects() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "protected");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
    store
        .retain_transcript_blob(&id, &descriptor)
        .expect("root");
    assert_eq!(
        store.scan_transcript_roots(&HashSet::from([descriptor.key.clone()]), Duration::ZERO),
        Err(BlobError::Busy)
    );
    fs::remove_dir_all(store.root.join("transcript-roots")).expect("lost registry");
    assert!(store.cleanup(Some(Duration::from_secs(1)), 100).is_err());
    assert!(store.descriptor(&descriptor.key).is_ok());
}

/// Another OS process cannot clean between object verification and root
/// durability.
#[test]
fn root_publication_excludes_cross_process_cleanup() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "protected");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
    let child = |busy: &str| {
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "blob_store::tests::blob_coordination_child",
                "--nocapture",
            ])
            .env("TAU_BLOB_TEST_ROOT", temp.path())
            .env("TAU_BLOB_TEST_BUSY", busy)
            .output()
            .expect("cleanup process");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    };
    store
        .retain_transcript_blob_with(&id, &descriptor, |registry| {
            child("yes");
            sync_dir(registry)
        })
        .expect("protected publication");
    child("no");
    assert!(store.descriptor(&descriptor.key).is_ok());
}

/// Overflow is a failed establishment, never permission to prune old history.
#[test]
fn manifest_bound_rejects_without_mutating_union() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "bounded");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
    store
        .retain_transcript_blob(&id, &descriptor)
        .expect("root");
    let roots = read_roots(
        manifest(&store, &id).parent().expect("owner"),
        &id,
        Access::ReadOnly,
    )
    .expect("roots");
    let encoded = encode_record(&roots, MANIFEST_MAX_BYTES).expect("encode");
    assert_eq!(
        encode_record(&roots, encoded.len() as u64),
        Ok(encoded.clone())
    );
    assert_eq!(
        encode_record(&roots, encoded.len() as u64 - 1),
        Err(BlobError::Invalid)
    );
    assert_eq!(roots.blobs.len(), 1);
}

/// An already retired agent cannot reacquire roots after history deletion.
#[test]
fn retired_transcript_cannot_reacquire_protection() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let id = owner(&store, "retired");
    let (_, descriptor) = put(&mut store, "tool", "connection", b"prepared", 1);
    let tombstone = tau_core::retired_agent_tombstone(&temp.path().join("agents"), &id);
    fs::create_dir_all(tombstone.parent().expect("parent")).expect("retired directory");
    fs::write(tombstone, []).expect("retired id");
    assert_eq!(
        store.retain_transcript_blob(&id, &descriptor),
        Err(BlobError::Unavailable)
    );
    assert!(!manifest(&store, &id).exists());
}

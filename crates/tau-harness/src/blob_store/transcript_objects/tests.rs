use std::os::unix::fs::{MetadataExt, symlink};

use super::*;
use crate::blob_store::tests::{put, stage_upload};

/// Reproduces the audited 4325782/f9bb9dda ordinary-object cleanup path.
///
/// Deliberately does not call the new metadata fallback or root-aware cleaner:
/// old cleaners traverse only canonical `blake3`, not arbitrary root siblings.
fn legacy_cleanup(store: &BlobStore, now: u64) {
    let _lock = store.lock(true).expect("legacy coordination");
    for entry in fs::read_dir(store.root.join("blake3")).expect("objects") {
        let entry = entry.expect("object");
        let Ok(_) = BlobKey::from_digest(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        let metadata: Metadata =
            read_json(&entry.path().join("meta.json")).expect("legacy metadata");
        if metadata.version == 1 && now.saturating_sub(metadata.last_put_at) >= 1 {
            store
                .detach(&entry.path())
                .expect("legacy detach and unlink");
        }
    }
}

/// Publishes a protected fixture without any new canonical reference event.
fn rooted_fixture() -> (tempfile::TempDir, BlobStore, BlobDescriptor) {
    rooted_fixture_with_identity(tau_proto::BlobIdentity::anonymous())
}

/// Reconstructs a historical object without routing a legacy identity through
/// new-upload admission, which only permits metadata-bound writes.
fn rooted_fixture_with_identity(
    identity: tau_proto::BlobIdentity,
) -> (tempfile::TempDir, BlobStore, BlobDescriptor) {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    fs::create_dir_all(temp.path().join("agents/history")).expect("agent");
    let descriptor = if identity == tau_proto::BlobIdentity::LegacyPayload {
        let bytes = b"prepared pixels";
        let descriptor = BlobDescriptor::from_bytes(bytes, identity.clone())
            .expect("describe legacy blob fixture");
        let _lock = store
            .lock(true)
            .expect("lock blob store for fixture preparation");
        let path = store
            .root
            .join("blake3")
            .join(identity.digest(bytes).to_hex().as_str());
        private_dir(&path).expect("create private blob directory");
        write_synced(&path.join("data"), bytes).expect("write durable blob bytes");
        write_json(
            &path.join("meta.json"),
            &Metadata {
                version: 1,
                size: bytes.len() as u64,
                last_put_at: 1,
                identity,
            },
        )
        .expect("write legacy blob metadata");
        descriptor
    } else {
        put(&mut store, "tool", "connection", b"prepared pixels", 1).1
    };
    store
        .retain_transcript_blob(
            &tau_proto::AgentId::parse("history").expect("agent id"),
            &descriptor,
        )
        .expect("root");
    (temp, store, descriptor)
}

/// Recreate the JSON layout that a pre-upgrade cleaner encountered.
fn restore_legacy_metadata(store: &BlobStore, descriptor: &BlobDescriptor) {
    let digest = store.storage_digest(&descriptor.key).expect("digest");
    let directory = store.root.join("blake3").join(digest.as_hex());
    let mut metadata = store.metadata(&descriptor.key).expect("metadata");
    metadata.version = 1;
    write_json(&directory.join("meta.json"), &metadata).expect("legacy record");
    fs::remove_file(directory.join("meta.cbor")).expect("remove current record");
}

/// Canonical unlink by an old cleaner preserves the inode and exact-key reads.
#[test]
fn legacy_cleanup_preserves_hardlink_and_private_read_fallback() {
    let (_temp, mut store, descriptor) =
        rooted_fixture_with_identity(tau_proto::BlobIdentity::LegacyPayload);
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let canonical = store.root.join("blake3").join(digest.as_hex()).join("data");
    let protected = store
        .root
        .join("transcript-objects")
        .join(digest.as_hex())
        .join("data");
    assert_eq!(
        fs::metadata(&canonical).expect("ordinary").ino(),
        fs::metadata(&protected).expect("protected").ino()
    );
    restore_legacy_metadata(&store, &descriptor);
    legacy_cleanup(&store, 100);
    assert!(!canonical.exists());
    assert!(protected.exists());
    assert_eq!(
        store.descriptor(&descriptor.key).expect("fallback"),
        descriptor
    );
    let BlobValue::Opened {
        read,
        descriptor: opened,
    } = store
        .open("provider", descriptor.key.clone())
        .expect("open")
    else {
        panic!("opened");
    };
    assert_eq!(opened, descriptor);
    let BlobValue::Chunk { bytes, eof, .. } = store.read("provider", &read, 0, 100).expect("read")
    else {
        panic!("chunk");
    };
    assert!(eof);
    verify(&descriptor, &bytes).expect("consumer verifies bytes");
    store
        .execute("provider", "provider", BlobOp::Close { read }, 100)
        .expect("close");
    assert_eq!(
        store.list("", 10, || true).expect("ordinary discovery"),
        BlobValue::Listed { entries: vec![] }
    );
    store
        .retain_transcript_blob(
            &tau_proto::AgentId::parse("history").expect("agent"),
            &descriptor,
        )
        .expect("new retained occurrence uses protected backing");
}

/// Explicit duplicate puts preserve immutable backing; a consumed ID is not a
/// put.
#[test]
fn duplicate_puts_never_mutate_protected_backing() {
    let (_temp, mut store, descriptor) = rooted_fixture();
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let protected = store.root.join("transcript-objects").join(digest.as_hex());
    let original_inode = fs::metadata(protected.join("data")).expect("data").ino();
    let (upload, duplicate) = put(&mut store, "tool", "connection", b"prepared pixels", 20);
    assert_eq!(duplicate, descriptor);
    assert_eq!(
        store.execute("tool", "connection", BlobOp::Finalize { upload }, 90),
        Err(BlobError::Unavailable)
    );
    let metadata: Metadata = Metadata::read(&protected, Access::ReadOnly).expect("metadata");
    assert_eq!(metadata.last_put_at, 20);
    assert_eq!(
        fs::metadata(protected.join("data")).expect("data").ino(),
        original_inode
    );
    verify(
        &descriptor,
        &read_bounded(&protected.join("data")).expect("bytes"),
    )
    .expect("immutable");
    {
        let _lock = store.lock(true).expect("lock blob store for detachment");
        store
            .detach(&store.root.join("blake3").join(digest.as_hex()))
            .expect("detach original blob storage");
    }
    let (_, restored) = put(&mut store, "tool", "connection", b"prepared pixels", 110);
    assert_eq!(restored, descriptor);
    assert_eq!(
        fs::metadata(store.root.join("blake3").join(digest.as_hex()).join("data"))
            .expect("canonical")
            .ino(),
        original_inode
    );
    assert_eq!(
        store.metadata(&descriptor.key).expect("age").last_put_at,
        110
    );
}

/// Damage only the protected descriptor, then retry the original explicit put.
fn reject_mismatched_alias(store: &mut BlobStore, digest: &StorageDigest) {
    let path = store
        .root
        .join("transcript-objects")
        .join(digest.as_hex())
        .join("meta.cbor");
    let mut metadata: Metadata =
        Metadata::read(path.parent().expect("directory"), Access::ReadOnly)
            .expect("protected metadata");
    metadata.size = 1;
    metadata
        .publish(path.parent().expect("directory"))
        .expect("damage protected size");
    let legacy = path.with_extension("json");
    metadata.version = 3;
    write_json(&legacy, &metadata).expect("legacy mismatched size");
    for record in [&path, &legacy] {
        let before = fs::read(record).expect("damaged metadata");
        let upload = stage_upload(store, "tool", "connection", b"prepared pixels", 20);
        assert_eq!(
            store.execute("tool", "connection", BlobOp::Finalize { upload }, 20),
            Err(BlobError::Integrity)
        );
        assert_eq!(fs::read(record).expect("protected metadata"), before);
        if record == &path {
            fs::remove_file(&path).expect("simulate legacy-only record");
        }
    }
    assert!(!path.exists());
}

#[test]
fn mismatched_alias_prevents_republication() {
    let (_temp, mut store, descriptor) = rooted_fixture();
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let ordinary = store.root.join("blake3").join(digest.as_hex());
    {
        let _lock = store.lock(true).expect("lock for detachment");
        store.detach(&ordinary).expect("detach ordinary object");
    }
    reject_mismatched_alias(&mut store, &digest);
    assert!(!ordinary.try_exists().expect("check ordinary object"));
    assert_eq!(
        store.open("provider", descriptor.key),
        Err(BlobError::Integrity)
    );
}

#[test]
fn mismatched_alias_prevents_ordinary_age_renewal() {
    let (_temp, mut store, descriptor) = rooted_fixture();
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    reject_mismatched_alias(&mut store, &digest);
    let path = store
        .root
        .join("blake3")
        .join(digest.as_hex())
        .join("meta.cbor");
    let metadata: Metadata = Metadata::read(path.parent().expect("directory"), Access::ReadOnly)
        .expect("ordinary metadata");
    assert_eq!(metadata.last_put_at, 1);
}

/// An independent old-style reupload can make a new inode without harming
/// roots.
#[test]
fn legacy_reupload_and_metadata_renewal_preserve_protected_bytes() {
    let (_temp, store, descriptor) =
        rooted_fixture_with_identity(tau_proto::BlobIdentity::LegacyPayload);
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let canonical = store.root.join("blake3").join(digest.as_hex());
    let protected = store.root.join("transcript-objects").join(digest.as_hex());
    let original_inode = fs::metadata(protected.join("data")).expect("data").ino();
    // Audited old duplicate publication verifies bytes and replaces only
    // metadata.
    {
        let _lock = store.lock(true).expect("legacy writer");
        verify(
            &descriptor,
            &read_bounded(&canonical.join("data")).expect("bytes"),
        )
        .expect("old duplicate verifies");
        fs::remove_file(canonical.join("meta.cbor")).expect("restore old layout");
        write_json(
            &canonical.join("meta.json"),
            &Metadata {
                identity: tau_proto::BlobIdentity::LegacyPayload,
                version: 1,
                size: descriptor.size.get(),
                last_put_at: 20,
            },
        )
        .expect("old metadata renewal");
    }
    assert_eq!(
        fs::metadata(protected.join("data")).expect("data").ino(),
        original_inode
    );
    legacy_cleanup(&store, 100);
    // The old missing-object branch writes a fresh staging inode, then renames.
    {
        let _lock = store.lock(true).expect("legacy writer");
        let staging = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(store.root.join("blake3"))
            .expect("staging");
        write_synced(&staging.path().join("data"), b"prepared pixels").expect("new inode");
        write_json(
            &staging.path().join("meta.json"),
            &Metadata {
                identity: tau_proto::BlobIdentity::LegacyPayload,
                version: 1,
                size: descriptor.size.get(),
                last_put_at: 110,
            },
        )
        .expect("new metadata");
        sync_dir(staging.path()).expect("stage sync");
        fs::rename(staging.path(), &canonical).expect("publish");
        sync_dir(&store.root.join("blake3")).expect("parent sync");
    }
    assert_ne!(
        fs::metadata(canonical.join("data")).expect("data").ino(),
        original_inode
    );
    assert_eq!(
        fs::metadata(protected.join("data")).expect("data").ino(),
        original_inode
    );
    verify(
        &descriptor,
        &read_bounded(&protected.join("data")).expect("bytes"),
    )
    .expect("immutable");
}

/// A damaged protected alias must reject new roots even if the canonical copy
/// works.
#[test]
fn corrupt_protected_alias_cannot_be_certified_by_ordinary_bytes() {
    let (_temp, store, descriptor) = rooted_fixture();
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let protected = store
        .root
        .join("transcript-objects")
        .join(digest.as_hex())
        .join("data");
    // Replace rather than mutate the shared inode, leaving canonical bytes
    // valid.
    fs::remove_file(&protected).expect("unlink alias");
    fs::write(&protected, b"wrong protected").expect("independent corrupt alias");
    assert_eq!(
        store.retain_transcript_blob(
            &tau_proto::AgentId::parse("history").expect("agent"),
            &descriptor
        ),
        Err(BlobError::Integrity)
    );
}

/// Backing publication without a committed root is a reclaimable orphan.
#[test]
fn backing_without_root_obeys_age_policy_and_disabled_retention() {
    let temp = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool", "connection", b"orphan", 1);
    {
        let _lock = store.lock(true).expect("exclusive preparation");
        store
            .protect_transcript_object(&descriptor)
            .expect("backing");
        // Simulated cancellation/crash before manifest publication.
    }
    store.cleanup(None, 100).expect("retention disabled");
    assert!(store.descriptor(&descriptor.key).is_ok());
    store
        .cleanup(Some(Duration::from_secs(1)), 100)
        .expect("age cleanup");
    assert_eq!(
        store.descriptor(&descriptor.key),
        Err(BlobError::Unavailable)
    );
}

/// Neither a symlink nor corrupt size can be certified as prepared durable
/// bytes.
#[test]
fn backing_rejects_symlink_and_wrong_size_metadata() {
    let (_temp, store, descriptor) = rooted_fixture();
    let digest = store
        .storage_digest(&descriptor.key)
        .expect("storage digest");
    let protected = store.root.join("transcript-objects").join(digest.as_hex());
    let data = protected.join("data");
    fs::remove_file(&data).expect("unlink");
    symlink(
        store.root.join("blake3").join(digest.as_hex()).join("data"),
        &data,
    )
    .expect("symlink");
    assert!(store.protect_transcript_object(&descriptor).is_err());
    fs::remove_file(&data).expect("unlink");
    fs::hard_link(
        store.root.join("blake3").join(digest.as_hex()).join("data"),
        &data,
    )
    .expect("restore link");
    Metadata {
        identity: tau_proto::BlobIdentity::LegacyPayload,
        version: 0,
        size: 1,
        last_put_at: 1,
    }
    .publish(&protected)
    .expect("wrong metadata size");
    assert_eq!(
        store.protect_transcript_object(&descriptor),
        Err(BlobError::Integrity)
    );
}

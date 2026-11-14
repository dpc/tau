use super::*;

/// Drives the real client uploader so store fixtures exercise metadata
/// admission and the producer's exact identity check rather than bypassing the
/// protocol.
fn upload(store: &mut ArtifactStore, filename: &str, mime: &str, now: u64) -> ArtifactDescriptor {
    let mut upload = tau_client::ArtifactUpload::with_metadata(
        b"same payload".to_vec(),
        Some(filename.into()),
        Some(mime.into()),
    )
    .expect("create metadata-aware upload");
    while let Some(op) = upload.next_op() {
        upload
            .accept(
                store
                    .execute("owner", "connection", op, now)
                    .expect("execute upload operation"),
            )
            .expect("accept upload response");
    }
    upload
        .descriptor()
        .expect("completed upload has descriptor")
        .clone()
}

/// Metadata survives deduplication, restart, list/stat, protected-only reads
/// and receipt retries; changed metadata never aliases equal payload bytes.
#[test]
fn immutable_metadata_roundtrip_restart_and_protected_reads() {
    let temp = tempfile::tempdir().expect("create artifact store directory");
    let mut store = ArtifactStore::new(temp.path());
    let first = upload(&mut store, "example.txt", "text/plain", 1);
    let renamed = upload(&mut store, "other.txt", "text/plain", 2);
    let retyped = upload(&mut store, "example.txt", "application/x-test", 3);
    assert_ne!(first.key, renamed.key);
    assert_ne!(first.key, retyped.key);
    assert_eq!(first, upload(&mut store, "example.txt", "text/plain", 4));
    assert_eq!(
        store
            .metadata(&first.key)
            .expect("load uploaded artifact metadata")
            .last_put_at,
        4
    );
    fs::create_dir_all(temp.path().join("agents/history")).expect("create history agent directory");
    store
        .retain_transcript_artifact(
            &tau_proto::AgentId::parse("history").expect("valid history agent id"),
            &first,
        )
        .expect("retain transcript artifact");
    let digest = store
        .storage_digest(&first.key)
        .expect("resolve uploaded artifact digest");
    fs::remove_dir_all(store.root.join("blake3").join(digest.as_hex()))
        .expect("remove original artifact storage");
    drop(store);
    let mut store = ArtifactStore::new(temp.path());
    assert_eq!(
        store
            .descriptor(&first.key)
            .expect("recover original descriptor"),
        first
    );
    assert_eq!(
        store
            .descriptor(&renamed.key)
            .expect("recover renamed descriptor"),
        renamed
    );
    let mut download = tau_client::ArtifactDownload::new(first.key.clone());
    while let Some(op) = download.next_op() {
        download
            .accept(
                store
                    .execute("owner", "connection", op, 5)
                    .expect("execute download operation"),
            )
            .expect("accept download response");
    }
    assert_eq!(download.descriptor(), Some(&first));
    assert_eq!(
        download
            .into_bytes()
            .expect("completed download contains bytes"),
        b"same payload"
    );
    let ArtifactValue::Listed { entries } =
        store.list("", 10, || true).expect("list stored artifacts")
    else {
        panic!("list")
    };
    assert!(entries.iter().any(|entry| entry.descriptor == renamed));
    assert!(entries.iter().any(|entry| entry.descriptor == retyped));
    let path = store
        .root
        .join("transcript-objects")
        .join(digest.as_hex())
        .join("meta.json");
    let mut metadata: Metadata = read_json(&path).expect("read retained artifact metadata");
    metadata.identity =
        tau_proto::ArtifactIdentity::metadata(Some("tampered".into()), Some("text/plain".into()))
            .expect("valid tampered metadata identity");
    replace_json(&path, &metadata).expect("write tampered metadata fixture");
    assert_eq!(
        store.protect_transcript_object(&first),
        Err(ArtifactError::Integrity)
    );
    let changed = store
        .descriptor(&first.key)
        .expect("load tampered artifact descriptor");
    assert_eq!(
        changed.verify(b"same payload"),
        Err(ArtifactError::Integrity)
    );
}

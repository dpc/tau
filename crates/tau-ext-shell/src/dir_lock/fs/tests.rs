use super::*;

#[test]
fn incompatible_or_corrupt_registry_is_not_reset() {
    let temp = tempfile::tempdir().expect("state directory");
    // Keep the original path in the test: a rename would let old and new
    // processes each grant locks based on a separate registry.
    let path = temp.path().join("registry.json");
    let mut valid_cbor = Vec::new();
    ciborium::into_writer(&FsRegistry::default(), &mut valid_cbor).expect("encode registry");
    let mut trailing_cbor = valid_cbor.clone();
    trailing_cbor.push(0);
    let mut future_cbor = Vec::new();
    ciborium::into_writer(
        &FsRegistry {
            version: FS_REGISTRY_VERSION + 1,
            ..FsRegistry::default()
        },
        &mut future_cbor,
    )
    .expect("encode future registry");

    let legacy_json = serde_json::to_vec_pretty(&FsRegistry::default()).expect("encode JSON");
    for (label, bytes) in [
        ("legacy JSON", legacy_json.as_slice()),
        ("empty file", b""),
        ("truncated CBOR", &valid_cbor[..valid_cbor.len() - 1]),
        ("trailing data", &trailing_cbor),
        ("future version", &future_cbor),
    ] {
        fs::write(&path, bytes).expect("seed registry");
        assert!(
            FsLockBackend::initialize(temp.path(), StateDirSource::Configured).is_err(),
            "{label} must prevent initialization"
        );
        assert_eq!(
            fs::read(&path).expect("read rejected registry"),
            bytes,
            "{label} must remain untouched"
        );
    }
}

#[cfg(unix)]
#[test]
fn dangling_registry_is_not_treated_as_absent() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("state directory");
    let path = temp.path().join("registry.json");
    let target = temp.path().join("missing");
    symlink(&target, &path).expect("seed dangling symlink");
    assert!(FsLockBackend::initialize(temp.path(), StateDirSource::Configured).is_err());
    assert_eq!(
        fs::read_link(path).expect("registry symlink preserved"),
        target
    );
}

#[test]
fn registry_keeps_original_path_and_preserves_full_u64_range() {
    let temp = tempfile::tempdir().expect("state directory");
    let mut lock_file = File::create(temp.path().join("registry.lock")).expect("open lock file");
    let registry = FsRegistry {
        generation: FsRegistryGeneration::from_raw(u64::MAX),
        next_waiter_id: DirLockWaiterId::from_raw(u64::MAX),
        next_auto_id: DirLockAutoId::from_raw(u64::MAX),
        ..FsRegistry::default()
    };
    write_registry(temp.path(), &mut lock_file, &registry).expect("publish registry");

    let registry = read_registry(temp.path()).expect("load registry");
    assert_eq!(registry.version, 0);
    assert_eq!(registry.generation.into_raw(), u64::MAX);
    assert_eq!(registry.next_waiter_id.0, u64::MAX);
    assert_eq!(registry.next_auto_id.0, u64::MAX);
    // The old backend starts with read_to_string on this same pathname. An
    // InvalidData error stops it before it can mistake a registry for empty.
    assert_eq!(
        fs::read_to_string(temp.path().join("registry.json"))
            .expect_err("the old reader must reject the CBOR registry")
            .kind(),
        path_std_io::ErrorKind::InvalidData
    );
}

/// Ensures saturated filesystem counters retain the maximum valid raw value
/// instead of introducing a new invalid or wrapped identity.
#[test]
fn semantic_id_filesystem_counters_saturate_at_full_u64_range() {
    assert_eq!(
        DirLockWaiterId::from_raw(u64::MAX).saturating_next().0,
        u64::MAX
    );
    assert_eq!(
        DirLockAutoId::from_raw(u64::MAX).saturating_next().0,
        u64::MAX
    );
    assert_eq!(
        FsRegistryGeneration::from_raw(u64::MAX)
            .saturating_next()
            .into_raw(),
        u64::MAX
    );
}

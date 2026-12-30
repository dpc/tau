use std::process::Command;

use super::*;

#[test]
fn local_image_verification_respects_lowered_store_limit() {
    use std::io::Cursor;

    let dir = tempfile::tempdir().expect("state");
    let mut store = BlobStore::new(dir.path());
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("encode PNG");
    let (_, descriptor) = put(&mut store, "session", "reader", png.get_ref(), 1);
    store.set_max_bytes(descriptor.size);
    assert_eq!(
        store.verified_image_bytes(&descriptor, &|| true),
        Ok(png.into_inner())
    );
    store.set_max_bytes(tau_proto::BlobSize::new(descriptor.size.get() - 1).expect("limit"));
    assert_eq!(
        store.verified_image_bytes(&descriptor, &|| true),
        Err(BlobError::Invalid)
    );
}

/// Exercise internal producers and image verification against the same root
/// as external transfers. A disconnected Finalize must not be replayed.
#[test]
fn forwarded_blob_worker_isolates_connections_and_checks_internal_bytes() {
    use std::os::unix::net::UnixListener;

    use tau_client::blob_socket::Stream;
    let dir = tempfile::tempdir_in("/tmp").expect("short path");
    let path = dir.path().join("socket");
    let listener = UnixListener::bind(&path).expect("bind");
    let mut root = BlobStore::new(dir.path());
    let server = std::thread::spawn(move || {
        let mut committed = false;
        while let Ok((socket, _)) = listener.accept() {
            let stream = Stream::new(&socket);
            while let Ok(op) = stream.request() {
                let finalize = matches!(op, BlobOp::Finalize { .. });
                let result = root.execute("shell", "connection", op, 1);
                if finalize {
                    assert!(result.is_ok());
                    if committed {
                        return root;
                    }
                    committed = true;
                }
                if stream.reply(&result).is_err() {
                    break;
                }
            }
            root.disconnect("connection");
        }
        panic!("listener failed")
    });
    let inner = dir.path().join("inner");
    let mut store = BlobStore::new(&inner);
    store.forward(path);
    let bytes = b"private original";
    let descriptor = store
        .put_original(
            "trace",
            "trace.jsonl",
            "application/x-ndjson",
            bytes,
            &|| false,
        )
        .expect("internal publication");
    assert_eq!(
        store
            .verified_image_bytes(&descriptor, &|| true)
            .expect("verify"),
        bytes
    );
    let mut forged = descriptor.clone();
    forged.identity = tau_proto::BlobIdentity::LegacyPayload;
    assert_eq!(
        store.verified_image_bytes(&forged, &|| true),
        Err(BlobError::Integrity)
    );
    let open = BlobOp::Open {
        key: descriptor.key.clone(),
    };
    let BlobValue::Opened { read, .. } =
        store.execute("a", "first", open.clone(), 1).expect("read")
    else {
        panic!("expected reader")
    };
    let close = BlobOp::Close { read };
    assert_eq!(
        store.execute("a", "second", close.clone(), 1),
        Err(BlobError::Permission)
    );
    store.disconnect("first");
    assert_eq!(
        store.execute("a", "first", close, 1),
        Err(BlobError::Unavailable)
    );
    store.set_max_bytes(tau_proto::BlobSize::new(2).expect("limit"));
    assert_eq!(
        store.execute("a", "first", open, 1),
        Err(BlobError::Invalid)
    );
    assert_eq!(
        store.execute(
            "a",
            "first",
            BlobOp::Begin {
                size: descriptor.size,
                identity: descriptor.identity.clone()
            },
            1
        ),
        Err(BlobError::Invalid)
    );
    let BlobValue::Upload { upload } = store
        .execute(
            "a",
            "first",
            BlobOp::Begin {
                size: tau_proto::BlobSize::new(0).expect("size"),
                identity: descriptor.identity.clone(),
            },
            1,
        )
        .expect("begin")
    else {
        panic!("upload")
    };
    let finalize = BlobOp::Finalize { upload };
    assert_eq!(
        store.execute("a", "first", finalize.clone(), 1),
        Err(BlobError::Unavailable)
    );
    assert_eq!(
        store.execute("a", "first", finalize, 1),
        Err(BlobError::Unavailable)
    );
    let root = server.join().expect("upstream");
    let empty = BlobDescriptor::from_bytes(&[], descriptor.identity.clone()).expect("empty");
    assert_eq!(root.descriptor(&empty.key), Ok(empty));
    assert_eq!(root.descriptor(&descriptor.key), Ok(descriptor));
    assert!(!inner.exists());
}

/// Losing a finalization reply leaves a readable original after restart, but
/// no reusable upload ID. A lower operational limit still rejects Open/Begin.
#[test]
fn larger_original_roundtrip_restart_and_policy() {
    let root = tempfile::tempdir().expect("store fixture");
    let bytes = vec![0xa5; 32 * 1024 * 1024];
    let mut store = BlobStore::new(root.path());
    let (upload, descriptor) = put(&mut store, "owner", "connection", &bytes, 1);
    drop(store);
    let mut store = BlobStore::new(root.path());
    assert_eq!(
        store.finalize("owner", "connection", &upload, 2),
        Err(BlobError::Unavailable)
    );
    assert_eq!(store.descriptor(&descriptor.key), Ok(descriptor.clone()));
    let mut download = tau_client::BlobDownload::with_max_bytes(
        descriptor.key.clone(),
        tau_proto::BlobSize::new(bytes.len() as u64).expect("valid fixture size"),
    );
    while let Some(op) = download.next_op() {
        if let BlobOp::Read { length, .. } = &op {
            assert!(*length as usize <= BLOB_CHUNK_BYTES);
        }
        download
            .accept(
                store
                    .execute("owner", "connection", op, 2)
                    .expect("execute download operation"),
            )
            .expect("accept download response");
    }
    assert_eq!(download.into_bytes().expect("verified original"), bytes);
    store.set_max_bytes(tau_proto::BlobSize::new(16 * 1024 * 1024).expect("lowered policy"));
    assert_eq!(
        store.open("connection", descriptor.key),
        Err(BlobError::Invalid)
    );
    assert_eq!(
        store.begin(
            "owner",
            "connection",
            tau_proto::BlobSize::new(16 * 1024 * 1024 + 1).expect("above operational limit"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        ),
        Err(BlobError::Invalid)
    );
}

/// Configured large originals run alone instead of multiplying the hard ceiling
/// by the transfer count; disconnect releases admission without allocating
/// data.
#[test]
fn large_upload_reservations_are_exclusive_and_released() {
    let root = tempfile::tempdir().expect("store fixture");
    let mut store = BlobStore::new(root.path());
    let largest = tau_proto::BlobSize::new(BLOB_MAX_BYTES).expect("maximum object size");
    store.set_max_bytes(largest);
    store
        .begin(
            "owner",
            "one",
            largest,
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        )
        .expect("exclusive large upload");
    assert_eq!(
        store.begin(
            "owner",
            "two",
            tau_proto::BlobSize::new(1).expect("small size"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        ),
        Err(BlobError::Busy)
    );
    store.disconnect("one");
    store
        .begin(
            "owner",
            "two",
            largest,
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        )
        .expect("capacity released");
}

/// Recent pages use last put, deterministic ties and prefix-before-limit
/// without renewal.
#[test]
fn discovery_ranks_full_store_and_finds_older_prefixes() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, old) = put(&mut store, "owner", "connection", b"old original", 1);
    for n in 0..12 {
        put(&mut store, "other-session", "connection", &[n], 10);
    }
    let BlobValue::Listed { entries } = store.list("", 10, || true).expect("whole-store list")
    else {
        panic!("list")
    };
    assert_eq!(entries.len(), 10);
    assert!(entries.iter().all(|entry| entry.last_put_at == 10));
    assert!(
        entries
            .windows(2)
            .all(|pair| pair[0].descriptor.key.as_str() < pair[1].descriptor.key.as_str())
    );
    let BlobValue::Listed { entries } = store
        .list(old.key.as_str(), 1, || true)
        .expect("older matching prefix")
    else {
        panic!("list")
    };
    assert_eq!(entries[0].descriptor, old);
    assert!(entries[0].descriptor.identity.mime_type().is_none());
    assert_eq!(
        store
            .metadata(&old.key)
            .expect("original metadata")
            .last_put_at,
        1
    );
    put(&mut store, "owner", "connection", b"old original", 20);
    let BlobValue::Listed { entries } = store.list("", 1, || true).expect("renewed original list")
    else {
        panic!("list")
    };
    assert_eq!(entries[0].descriptor, old);
    assert_eq!(entries[0].last_put_at, 20);
}

/// Canceled scans never return a plausible partial top-N page; corrupt entries
/// are ignored.
#[test]
fn discovery_cancellation_and_metadata_only_listing_are_bounded() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    assert_eq!(store.list("", 10, || false), Err(BlobError::Busy));
    let (_, png) = put(
        &mut store,
        "owner",
        "connection",
        b"\x89PNG\r\n\x1a\nnot a decoded image",
        1,
    );
    let BlobValue::Listed { entries } = store.list("", 10, || true).expect("metadata") else {
        panic!("list")
    };
    assert_eq!(entries[0].descriptor, png);
    assert!(entries[0].descriptor.identity.mime_type().is_none());
    fs::write(
        store
            .root
            .join("blake3")
            .join(
                store
                    .storage_digest(&png.key)
                    .expect("storage digest")
                    .as_hex(),
            )
            .join("meta.cbor"),
        b"bad metadata",
    )
    .expect("corrupt metadata fixture");
    let BlobValue::Listed { entries } = store.list("", 10, || true).expect("skip corrupt metadata")
    else {
        panic!("list")
    };
    assert!(entries.is_empty());
}

/// Begin and write a fixture upload so tests can inspect Finalize failures.
pub(super) fn stage_upload(
    store: &mut BlobStore,
    owner: &str,
    connection: &str,
    bytes: &[u8],
    now: u64,
) -> BlobUploadId {
    let BlobValue::Upload { upload } = store
        .execute(
            owner,
            connection,
            BlobOp::Begin {
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
                size: tau_proto::BlobSize::new(bytes.len() as u64).expect("bounded fixture"),
            },
            now,
        )
        .expect("begin fixture upload")
    else {
        panic!("upload")
    };
    for (index, chunk) in bytes.chunks(BLOB_CHUNK_BYTES).enumerate() {
        store
            .execute(
                owner,
                connection,
                BlobOp::Write {
                    upload: upload.clone(),
                    offset: (index * BLOB_CHUNK_BYTES) as u64,
                    bytes: chunk.to_vec(),
                },
                now,
            )
            .expect("write fixture chunk");
    }
    upload
}

pub(crate) fn put(
    store: &mut BlobStore,
    owner: &str,
    connection: &str,
    bytes: &[u8],
    now: u64,
) -> (BlobUploadId, BlobDescriptor) {
    let upload = stage_upload(store, owner, connection, bytes, now);
    let BlobValue::Descriptor(descriptor) = store
        .execute(
            owner,
            connection,
            BlobOp::Finalize {
                upload: upload.clone(),
            },
            now,
        )
        .expect("finalize fixture upload")
    else {
        panic!("descriptor")
    };
    (upload, descriptor)
}

/// Original identity excludes hints and creator sessions; new duplicates renew
/// shared age, while a consumed ID fails without renewal.
#[test]
fn fresh_duplicates_renew_age_but_consumed_ids_do_not() {
    let temp = tempfile::tempdir().expect("private root");
    let mut first = BlobStore::new(temp.path());
    let (upload, descriptor) = put(
        &mut first,
        "image/session-a",
        "one",
        b"original\0bytes",
        100,
    );
    let mut second = BlobStore::new(temp.path());
    let (_, duplicate) = put(
        &mut second,
        "shell/session-b",
        "two",
        b"original\0bytes",
        200,
    );
    assert_eq!(descriptor, duplicate);
    assert_eq!(
        second
            .metadata(&descriptor.key)
            .expect("metadata")
            .last_put_at,
        200
    );
    drop(first);
    assert_eq!(
        second.execute(
            "image/session-a",
            "reconnected",
            BlobOp::Finalize {
                upload: upload.clone(),
            },
            300,
        ),
        Err(BlobError::Unavailable)
    );
    assert_eq!(
        second
            .metadata(&descriptor.key)
            .expect("metadata")
            .last_put_at,
        200
    );
    assert_eq!(
        second.execute(
            "other/session-a",
            "reconnected",
            BlobOp::Finalize { upload },
            300
        ),
        Err(BlobError::Unavailable)
    );
    let (_, rolled_back) = put(
        &mut second,
        "shell/session-b",
        "two",
        b"original\0bytes",
        150,
    );
    assert_eq!(rolled_back, descriptor);
    assert_eq!(
        second
            .metadata(&descriptor.key)
            .expect("metadata")
            .last_put_at,
        200
    );
    assert_eq!(
        fs::read_dir(temp.path().join("blobs/blake3"))
            .expect("object directory")
            .count(),
        1
    );
}

/// Exact retransmission repairs response loss; gaps, overlapping extensions,
/// conflicting bytes, partial finalize, and unrelated connection writers fail.
#[test]
fn writes_are_bounded_and_retry_safe() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let BlobValue::Upload { upload } = store
        .begin(
            "owner/session",
            "one",
            tau_proto::BlobSize::new(4).expect("size"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        )
        .expect("begin upload")
    else {
        panic!("upload")
    };
    assert_eq!(
        store.write("one", &upload, 0, b"ab"),
        Ok(BlobValue::Written { next_offset: 2 })
    );
    assert_eq!(
        store.write("one", &upload, 0, b"ab"),
        Ok(BlobValue::Written { next_offset: 2 })
    );
    assert_eq!(
        store.write("one", &upload, 0, b"ax"),
        Err(BlobError::Integrity)
    );
    assert_eq!(
        store.write("one", &upload, 1, b"bc"),
        Err(BlobError::Integrity)
    );
    assert_eq!(
        store.write("one", &upload, 3, b"d"),
        Err(BlobError::Invalid)
    );
    assert_eq!(
        store.write("other", &upload, 2, b"cd"),
        Err(BlobError::Permission)
    );
    assert_eq!(
        store.finalize("owner/session", "one", &upload, 1),
        Err(BlobError::Invalid)
    );
    store.write("one", &upload, 2, b"cd").expect("finish bytes");
    assert_eq!(
        store.finalize("owner/other-session", "one", &upload, 2),
        Err(BlobError::Permission)
    );
    assert_eq!(
        store.finalize("owner/session", "other", &upload, 2),
        Err(BlobError::Permission)
    );
    assert!(store.finalize("owner/session", "one", &upload, 2).is_ok());
    assert!(matches!(
        tau_proto::BlobSize::new(BLOB_MAX_BYTES + 1),
        Err(BlobError::Invalid)
    ));
    assert_eq!(BlobUploadId::parse("../escape"), Err(BlobError::Invalid));
}

/// An open bounded read protects originals across independent store instances;
/// stat and reads do not renew age, and cleanup rechecks a concurrent renewal.
#[test]
fn active_reads_cleanup_and_renewal_serialize_under_stable_lock() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "shell/one", "one", b"abc", 10);
    let cleaner = BlobStore::new(temp.path());
    let BlobValue::Opened { read, .. } = store
        .open("two", descriptor.key.clone())
        .expect("open read")
    else {
        panic!("open")
    };
    assert_eq!(
        cleaner.cleanup(Some(Duration::from_secs(1)), 100),
        Err(BlobError::Busy)
    );
    assert_eq!(
        store.read("two", &read, 0, 3).expect("read chunk"),
        BlobValue::Chunk {
            offset: 0,
            bytes: b"abc".to_vec(),
            eof: true
        }
    );
    assert!(
        store.read("two", &read, 0, 3).is_ok(),
        "last chunk remains retryable"
    );
    assert_eq!(
        store
            .metadata(&descriptor.key)
            .expect("metadata")
            .last_put_at,
        10
    );
    store
        .execute("shell/one", "two", BlobOp::Close { read }, 100)
        .expect("close read");
    put(&mut store, "other/two", "three", b"abc", 100);
    cleaner
        .cleanup(Some(Duration::from_secs(10)), 105)
        .expect("cleanup before expiry");
    assert!(store.descriptor(&descriptor.key).is_ok());
    cleaner
        .cleanup(Some(Duration::from_secs(10)), 110)
        .expect("cleanup at expiry");
    assert_eq!(
        store.execute(
            "shell/one",
            "one",
            BlobOp::Open {
                key: descriptor.key.clone(),
            },
            110
        ),
        Err(BlobError::NotFound)
    );
}

/// Session deletion cannot delete a shared original, but different roots do not
/// resolve the same digest unless bytes are explicitly put there.
#[test]
fn cross_session_lifetime_and_separate_roots() {
    let a = tempfile::tempdir().expect("first private root");
    let b = tempfile::tempdir().expect("second private root");
    fs::create_dir_all(a.path().join("sessions/one")).expect("seed session");
    let mut first = BlobStore::new(a.path());
    let (_, descriptor) = put(&mut first, "tool/one", "one", b"shared", 1);
    fs::remove_dir_all(a.path().join("sessions/one")).expect("delete session");
    let mut same = BlobStore::new(a.path());
    assert!(
        same.execute(
            "tool/two",
            "two",
            BlobOp::Stat {
                key: descriptor.key.clone()
            },
            2
        )
        .is_ok()
    );
    let mut other = BlobStore::new(b.path());
    assert_eq!(
        other.execute(
            "tool/two",
            "two",
            BlobOp::Stat {
                key: descriptor.key.clone()
            },
            2
        ),
        Err(BlobError::Unavailable)
    );
    assert_eq!(
        put(&mut other, "tool/two", "two", b"shared", 2).1,
        descriptor
    );
}

/// Cleanup preserves uncertain/future metadata; it must never substitute mtime
/// or epoch zero, and disabled retention leaves originals alone.
#[test]
fn cleanup_preserves_future_and_corrupt_metadata() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/one", "one", b"future", 100);
    store
        .cleanup(Some(Duration::from_secs(1)), 10)
        .expect("future age");
    store.cleanup(None, 1000).expect("disabled cleanup");
    let object = store.root.join("blake3").join(
        store
            .storage_digest(&descriptor.key)
            .expect("storage digest")
            .as_hex(),
    );
    fs::write(object.join("meta.cbor"), b"{broken").expect("corrupt metadata");
    assert_eq!(
        store.cleanup(Some(Duration::from_secs(1)), 1000),
        Err(BlobError::Integrity)
    );
    assert!(object.join("data").exists());
    assert_eq!(put_corrupt_duplicate(&mut store), Err(BlobError::Integrity));
}

/// A corrupt receipt must not obstruct original retention in the later cleanup
/// domain, and the warning counts the skipped receipt without its locator.
#[test]
fn corrupt_receipt_reports_integrity_after_expired_original_cleanup() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/one", "one", b"expired", 1);
    let corrupt_operation = store.root.join("operations").join(new_id());
    private_dir(&corrupt_operation).expect("corrupt operation directory");
    let receipt_path = corrupt_operation.join("receipt.json");
    fs::write(&receipt_path, b"{broken").expect("corrupt receipt");
    let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 10);
    assert_eq!(report.result(), Err(BlobError::Integrity));
    assert_eq!(
        report.to_string(),
        "shared blob cleanup completed with preserved entries; skipped transfer bookkeeping: 1"
    );
    assert!(receipt_path.exists());
    assert_eq!(
        store.descriptor(&descriptor.key),
        Err(BlobError::Unavailable)
    );
}

/// A missing receipt remains an ordinary fail-fast filesystem error and must
/// not permit cleanup to detach an otherwise expired original afterward.
#[test]
fn missing_receipt_stops_before_original_cleanup() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/one", "one", b"expired", 1);
    private_dir(&store.root.join("operations").join(new_id()))
        .expect("incomplete operation directory");
    let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 10);
    assert_eq!(report.result(), Err(BlobError::Unavailable));
    assert!(!report.has_findings());
    assert!(store.descriptor(&descriptor.key).is_ok());
}

/// Corrupt original metadata encountered before an expired healthy sibling is
/// preserved and reported without preventing that sibling's removal.
#[test]
fn corrupt_original_continues_to_later_expired_sibling() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, first) = put(&mut store, "tool/one", "one", b"first", 1);
    let (_, second) = put(&mut store, "tool/one", "one", b"second", 1);
    let mut enumerated = fs::read_dir(store.root.join("blake3"))
        .expect("object directory")
        .map(|entry| entry.expect("object entry").file_name())
        .collect::<Vec<_>>();
    assert_eq!(enumerated.len(), 2);
    let corrupt_name = enumerated.remove(0);
    let corrupt_key = [&first, &second]
        .into_iter()
        .find(|descriptor| {
            store
                .storage_digest(&descriptor.key)
                .expect("storage digest")
                .as_hex()
                == corrupt_name.to_string_lossy()
        })
        .expect("enumerated corrupt descriptor");
    let expired_key = [&first, &second]
        .into_iter()
        .find(|descriptor| descriptor.key != corrupt_key.key)
        .expect("healthy sibling descriptor");
    let metadata_path = store
        .root
        .join("blake3")
        .join(corrupt_name)
        .join("meta.cbor");
    fs::write(&metadata_path, b"{broken").expect("corrupt metadata");
    let report = store.cleanup_reporting(Some(Duration::from_secs(1)), 10);
    assert_eq!(report.result(), Err(BlobError::Integrity));
    assert_eq!(
        report.to_string(),
        "shared blob cleanup completed with preserved entries; skipped object metadata: 1"
    );
    assert!(metadata_path.exists());
    assert_eq!(
        store.descriptor(&expired_key.key),
        Err(BlobError::Unavailable)
    );
}

fn put_corrupt_duplicate(store: &mut BlobStore) -> Result<BlobValue, BlobError> {
    let BlobValue::Upload { upload } = store.begin(
        "tool/one",
        "one",
        tau_proto::BlobSize::new(6)?,
        tau_proto::BlobIdentity::metadata(None, None)?,
    )?
    else {
        panic!("upload")
    };
    store.write("one", &upload, 0, b"future")?;
    store.finalize("tool/one", "one", &upload, 1001)
}

/// Legacy staged bytes are never published, even before their recorded expiry.
/// Bounded startup cleanup still removes the expired intent.
#[test]
fn legacy_intent_is_unavailable_and_cleaned_at_expiry() {
    let temp = tempfile::tempdir().expect("private root");
    let store = BlobStore::new(temp.path());
    let _lock = store.lock(true).expect("coordinate fixture");
    let id = BlobUploadId::parse(new_id()).expect("upload identity");
    let path = store.root.join("operations").join(id.as_str());
    private_dir(&path).expect("intent directory");
    let key = BlobKey::from_digest(blake3::hash(b"bytes").to_hex().as_str()).expect("valid key");
    write_synced(&path.join("data"), b"bytes").expect("intent bytes");
    let historical = serde_json::json!({
        "version": 1, "owner": "tool/session", "descriptor": {"key": key, "size": 5},
        "put_at": 50, "expires_at": 1000, "complete": false,
    });
    write_json(&path.join("receipt.json"), &historical).expect("historical intent metadata");
    sync_dir(&path).expect("sync intent");
    sync_dir(&store.root.join("operations")).expect("sync publication");
    drop(_lock);
    drop(store);
    let mut store = BlobStore::new(temp.path());
    assert_eq!(
        store.finalize("tool/session", "restarted", &id, 100),
        Err(BlobError::Unavailable)
    );
    assert_eq!(store.descriptor(&key), Err(BlobError::Unavailable));
    store.cleanup(None, 999).expect("preserve unexpired intent");
    assert_eq!(fs::read(path.join("data")).expect("intent bytes"), b"bytes");
    store.cleanup(None, 1000).expect("expire receipt");
    assert!(!path.exists());
    assert_eq!(
        store.finalize("tool/session", "restarted", &id, 1001),
        Err(BlobError::Unavailable)
    );
    assert_eq!(store.descriptor(&key), Err(BlobError::Unavailable));
}

/// Disconnect, explicit abort, and non-renewable timeout release transfer
/// budgets without deleting any object whose publication already won.
#[test]
fn cancellation_expiry_and_admission_are_bounded() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (finished, descriptor) = put(&mut store, "tool/session", "one", b"keep", 1);
    store
        .execute("tool/session", "one", BlobOp::Abort { upload: finished }, 2)
        .expect("abort completed upload");
    let disconnected: Vec<_> = (0..TRANSFER_LIMIT)
        .map(|_| {
            let BlobValue::Upload { upload } = store
                .begin(
                    "tool/session",
                    "one",
                    tau_proto::BlobSize::new(16 * 1024 * 1024).expect("size"),
                    tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
                )
                .expect("admit bounded upload")
            else {
                panic!("upload");
            };
            upload
        })
        .collect();
    assert_eq!(
        store.begin(
            "tool/session",
            "one",
            tau_proto::BlobSize::new(0).expect("size"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        ),
        Err(BlobError::Busy)
    );
    store.disconnect("one");
    assert_eq!(
        store.finalize("tool/session", "two", &disconnected[0], 3),
        Err(BlobError::Unavailable)
    );
    store
        .begin(
            "tool/session",
            "two",
            tau_proto::BlobSize::new(0).expect("size"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        )
        .expect("capacity recovered");
    store.expire(Instant::now() + TRANSFER_LIFETIME);
    assert!(store.uploads.is_empty());
    let BlobValue::Opened { read, .. } = store
        .open("two", descriptor.key.clone())
        .expect("open read")
    else {
        panic!("read")
    };
    store.expire(Instant::now() + TRANSFER_LIFETIME);
    assert_eq!(store.read("two", &read, 0, 1), Err(BlobError::Unavailable));
    assert!(store.descriptor(&descriptor.key).is_ok());
}

/// Ensures an active read makes finalization Busy without consuming the upload,
/// and Abort releases that upload without disturbing the read or committed
/// data.
#[test]
fn busy_finalize_preserves_upload_until_abort_releases_it() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/session", "one", b"committed", 1);
    let BlobValue::Opened { read, .. } = store
        .open("reader", descriptor.key.clone())
        .expect("open read")
    else {
        panic!("read")
    };
    let BlobValue::Upload { upload } = store
        .begin(
            "tool/session",
            "uploader",
            tau_proto::BlobSize::new(3).expect("size"),
            tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
        )
        .expect("begin upload")
    else {
        panic!("upload")
    };
    store
        .write("uploader", &upload, 0, b"new")
        .expect("write upload");

    assert_eq!(
        store.finalize("tool/session", "uploader", &upload, 2),
        Err(BlobError::Busy)
    );
    assert!(store.uploads.contains_key(&upload));
    store
        .execute(
            "tool/session",
            "uploader",
            BlobOp::Abort {
                upload: upload.clone(),
            },
            2,
        )
        .expect("abort busy upload");
    assert!(!store.uploads.contains_key(&upload));
    assert!(store.read("reader", &read, 0, 9).is_ok());
    assert!(store.descriptor(&descriptor.key).is_ok());
}

/// Fake client state machines exercise multi-chunk wire encoding, original-byte
/// verification and transfer-ID lifetime without a provider, network, or shell.
#[test]
fn client_wire_store_roundtrip_preserves_original_bytes() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let bytes: Vec<u8> = (0..BLOB_CHUNK_BYTES + 37)
        .map(|i| (i % 251) as u8)
        .collect();
    let mut upload = tau_client::BlobUpload::new(bytes.clone()).expect("bounded original");
    while let Some(op) = upload.next_op() {
        let request = tau_proto::BlobRequest {
            request_id: "request".parse().expect("valid request"),
            expected_session_id: "session".parse().expect("session identifier"),
            op,
        };
        let message = tau_proto::HarnessInputMessage::BlobRequest(request);
        assert!(tau_proto::blob_frame_fits(&message));
        let mut encoded = Vec::new();
        tau_proto::encode_message(&mut encoded, &message).expect("encode request");
        let decoded =
            tau_proto::decode_message_from_slice::<tau_proto::HarnessInputMessage>(&encoded)
                .expect("decode request");
        let tau_proto::HarnessInputMessage::BlobRequest(request) = decoded else {
            panic!("request")
        };
        let response = store
            .execute("tool/session", "one", request.op.clone(), 100)
            .expect("execute request");
        match request.op {
            op @ BlobOp::Write { .. } => assert_eq!(
                store.execute("tool/session", "one", op, 200),
                Ok(response.clone())
            ),
            op @ BlobOp::Finalize { .. } => assert_eq!(
                store.execute("tool/session", "one", op, 200),
                Err(BlobError::Unavailable)
            ),
            _ => {}
        }
        upload.accept(response).expect("upload response");
    }
    let key = upload
        .descriptor()
        .expect("published descriptor")
        .key
        .clone();
    let mut download = tau_client::BlobDownload::new(key.clone());
    while let Some(op) = download.next_op() {
        let response =
            tau_proto::HarnessOutputMessage::BlobResult(Box::new(tau_proto::BlobResult {
                request_id: "request".parse().expect("valid request"),
                result: store.execute("other/session", "two", op, 300),
            }));
        assert!(tau_proto::blob_frame_fits(&response));
        let mut encoded = Vec::new();
        tau_proto::encode_message(&mut encoded, &response).expect("encode response");
        let tau_proto::HarnessOutputMessage::BlobResult(response) =
            tau_proto::decode_message_from_slice(&encoded).expect("decode response")
        else {
            panic!("result")
        };
        download
            .accept(response.result.expect("read response"))
            .expect("valid range");
    }
    assert_eq!(download.into_bytes().expect("verified original"), bytes);
    assert_eq!(store.metadata(&key).expect("metadata").last_put_at, 100);
}

/// Crash-detached originals and incomplete private publication directories are
/// recovered independently of session cleanup and with retention disabled.
#[test]
fn cleanup_recovers_detach_and_staging_without_references() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/session", "one", b"old", 1);
    let object = store.root.join("blake3").join(
        store
            .storage_digest(&descriptor.key)
            .expect("storage digest")
            .as_hex(),
    );
    fs::rename(object, store.root.join(".cleanup").join(new_id())).expect("crash detach");
    let staged = store.root.join("operations/.staging-incomplete");
    private_dir(&staged).expect("staging directory");
    write_synced(&staged.join("data"), b"partial").expect("partial bytes");
    store.cleanup(None, 10).expect("recover detach");
    assert!(!staged.exists());
    assert_eq!(
        fs::read_dir(store.root.join(".cleanup"))
            .expect("cleanup directory")
            .count(),
        0
    );
}

/// Published originals and metadata are owner-private; fresh stores have no
/// operation records, even after maintenance.
#[test]
fn published_storage_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/session", "one", b"bytes", 1);
    let object = store.root.join("blake3").join(
        store
            .storage_digest(&descriptor.key)
            .expect("storage digest")
            .as_hex(),
    );
    assert_eq!(
        fs::metadata(&object)
            .expect("object permissions")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(object.join("data"))
            .expect("data permissions")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(object.join("meta.cbor"))
            .expect("metadata permissions")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    store.cleanup(None, 2).expect("clean fresh store");
    assert!(!store.root.join("operations").exists());
}

/// The stable lock protects active reads across actual OS processes, not merely
/// the worker's process-local maps; release permits a later cleanup pass.
#[test]
fn active_read_coordination_crosses_processes() {
    let temp = tempfile::tempdir().expect("private root");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut store, "tool/session", "one", b"cross-process", 1);
    let BlobValue::Opened { read, .. } = store
        .open("one", descriptor.key.clone())
        .expect("open read")
    else {
        panic!("read")
    };
    for busy in [true, false] {
        if !busy {
            store
                .execute(
                    "tool/session",
                    "one",
                    BlobOp::Close { read: read.clone() },
                    2,
                )
                .expect("close read");
        }
        let result = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "blob_store::tests::blob_coordination_child",
                "--nocapture",
            ])
            .env("TAU_BLOB_TEST_ROOT", temp.path())
            .env("TAU_BLOB_TEST_BUSY", if busy { "yes" } else { "no" })
            .output()
            .expect("run coordination child");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(
        store.descriptor(&descriptor.key),
        Err(BlobError::Unavailable)
    );
}

/// Child half of the cross-process lock oracle; ordinary test runs do no work.
#[test]
fn blob_coordination_child() {
    let Some(root) = std::env::var_os("TAU_BLOB_TEST_ROOT") else {
        return;
    };
    let store = BlobStore::new(Path::new(&root));
    let result = store.cleanup(Some(Duration::from_secs(1)), 10);
    if std::env::var("TAU_BLOB_TEST_BUSY").expect("child mode") == "yes" {
        assert_eq!(result, Err(BlobError::Busy));
    } else {
        assert_eq!(result, Ok(()));
    }
}

#[test]
fn sharing_fetch_verifies_concurrent_copy_under_reader_lock() {
    let temp = tempfile::tempdir().expect("fixture");
    let mut reader = BlobStore::new(temp.path());
    let (_, descriptor) = put(&mut reader, "owner", "conn", b"abc", 10);
    reader.open("reader", descriptor.key.clone()).expect("open");
    let store = BlobStore::new(temp.path());
    let other =
        BlobDescriptor::from_bytes(b"xyz", descriptor.identity.clone()).expect("descriptor");
    assert_eq!(store.ingest(&other, b"xyz", || true), Err(BlobError::Busy));
    assert_eq!(store.ingest(&descriptor, b"abc", || true), Ok(()));
    assert_eq!(
        store
            .metadata(&descriptor.key)
            .expect("metadata")
            .last_put_at,
        10
    );

    let digest = store
        .find_storage_digest(&descriptor.key)
        .expect("lookup")
        .expect("present");
    fs::write(
        store
            .object_directory(&digest)
            .expect("directory")
            .join("data"),
        b"abd",
    )
    .expect("corrupt");
    assert_eq!(
        store.ingest(&descriptor, b"abc", || true),
        Err(BlobError::Integrity)
    );
}

#[test]
fn sharing_rejects_invalid_or_cancelled_copy() {
    let temp = tempfile::tempdir().expect("valid sharing fixture");
    let store = BlobStore::new(temp.path());
    let descriptor = BlobDescriptor::from_bytes(
        b"abc",
        tau_proto::BlobIdentity::metadata(None, None).expect("valid sharing fixture"),
    )
    .expect("valid sharing fixture");
    assert_eq!(
        store.ingest(&descriptor, b"abd", || true),
        Err(BlobError::Integrity)
    );
    assert_eq!(
        store.ingest(&descriptor, b"abc", || false),
        Err(BlobError::Unavailable)
    );
    // Revoke exactly when the complete private copy exists but is not
    // visible under its catalog name. It must be removed on unwind.
    let staging = || {
        fs::read_dir(store.root.join("blake3"))
            .expect("catalog")
            .flatten()
            .any(|entry| entry.path().join("meta.cbor").exists())
    };
    assert_eq!(
        store.ingest(&descriptor, b"abc", || !staging()),
        Err(BlobError::Unavailable)
    );
    assert!(!staging());
    assert!(
        store
            .find_storage_digest(&descriptor.key)
            .expect("valid sharing fixture")
            .is_none()
    );
}

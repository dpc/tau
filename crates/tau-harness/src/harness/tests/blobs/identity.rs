use tau_proto::{BlobDescriptor, BlobHasher, BlobIdentity, BlobKey, BlobSize};

use super::*;

// Fixed from the historical V1 preimage, including its u64be payload length.
const V1_DIGEST: &str = "24546fd8787b92e1893c4ec1425999f5d37776d7b1b67b94844b5e34a7eba950";
const V1_KEY: &str = "24546fd8787b92e1893c4ec1";
const V1_METADATA: &[u8] = br#"{
    "version": 2,
    "size": 7,
    "last_put_at": 1,
    "identity": {"MetadataV1": {"filename": "\u00e9.txt", "mime_type": "text/plain"}}
}"#;
const V2_DIGEST: &str = "86484fd11ba2885c1721ec454b64de110c3629586e716f71408a0fbf6456df2a";
const PAYLOAD: &[u8] = b"payload";

/// Exercises the persisted V1 object through real harness RPC and the client
/// verifier, alongside a V2 upload whose key was computed without a size.
#[test]
fn blob_rpc_reads_historical_metadata_and_publishes_streamed_identity() {
    let temp = TempDir::new().expect("private root");
    let catalog = temp.path().join("blobs/blake3");
    let old = catalog.join(V1_DIGEST);
    std::fs::create_dir_all(&old).expect("seed historical object directory");
    std::fs::write(old.join("meta.json"), V1_METADATA).expect("seed historical metadata");
    std::fs::write(old.join("data"), PAYLOAD).expect("seed historical object");

    // Identity verification starts after retention releases the seeded store.
    crate::retention_cleanup::finish_next_cleanup_during_startup();
    let mut h = quiet_provider_harness_ephemeral(temp.path()).expect("harness");
    let sink = connect_activated_blob_extension(&mut h);
    let old_key = BlobKey::parse(V1_KEY).expect("historical short key");
    let (historical, bytes) = download(&mut h, &sink, &old_key).expect("verify historical blob");
    assert_eq!(bytes, PAYLOAD);
    assert_eq!(
        historical.identity,
        BlobIdentity::MetadataV1 {
            filename: Some("é.txt".into()),
            mime_type: Some("text/plain".into()),
        }
    );
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            BlobOp::Begin {
                size: BlobSize::new(7).expect("fixture size"),
                identity: historical.identity,
            },
        ),
        Err(BlobError::Invalid),
    );

    let mut hash = BlobHasher::begin(Some("é.txt"), Some("text/plain")).expect("valid metadata");
    hash.update(b"pay");
    hash.update(b"load");
    let new_key = hash.finish();
    let published = upload(&mut h, &sink, "é.txt", "text/plain", PAYLOAD.to_vec());
    assert_eq!(published.key, new_key);
    assert!(matches!(
        published.identity,
        BlobIdentity::MetadataV2 { .. }
    ));
    let (downloaded, bytes) = download(&mut h, &sink, &new_key).expect("verify current blob");
    assert_eq!(downloaded, published);
    assert_eq!(bytes, PAYLOAD);
    assert!(old.join("meta.cbor").is_file());
    assert!(!old.join("meta.json").exists());

    // Keep the same length so only digest verification can reject either
    // payload.
    for (path, key) in [(&old, &old_key), (&catalog.join(V2_DIGEST), &new_key)] {
        std::fs::write(path.join("data"), b"payloaD").expect("alter persisted bytes");
        assert_eq!(download(&mut h, &sink, key), Err(BlobError::Integrity));
    }
}

/// Audio producers can hash chunks before they know the encoded utterance size.
#[test]
fn blob_rpc_audio_upload_matches_producer_hash() {
    let temp = TempDir::new().expect("private root");
    crate::retention_cleanup::finish_next_cleanup_during_startup();
    let mut h = quiet_provider_harness_ephemeral(temp.path()).expect("harness");
    let sink = connect_activated_blob_extension(&mut h);
    let (name, mime) = ("utterance-001.ogg", "audio/ogg");
    let chunks: [&[u8]; 3] = [b"OggS\0\xff", b"first-packet", b"last-packet"];
    let mut hash = BlobHasher::begin(Some(name), Some(mime)).expect("audio metadata");
    for chunk in chunks {
        hash.update(chunk);
    }
    let key = hash.finish();
    let expected_bytes = chunks.concat();
    let published = upload(&mut h, &sink, name, mime, expected_bytes.clone());
    assert_eq!(published.key, key);
    assert_eq!(
        download(&mut h, &sink, &key),
        Ok((published, expected_bytes))
    );
}

/// Runs the real SDK upload to completion through harness RPC.
pub(super) fn upload(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    name: &str,
    mime: &str,
    bytes: Vec<u8>,
) -> BlobDescriptor {
    let mut upload =
        tau_client::BlobUpload::with_metadata(bytes, Some(name.into()), Some(mime.into()))
            .expect("valid upload");
    while let Some(op) = upload.next_op() {
        upload
            .accept(rpc(h, sink, op).expect("upload RPC"))
            .expect("verify upload response");
    }
    upload.descriptor().expect("published descriptor").clone()
}

/// Downloads through the active harness and releases the reader even on
/// rejection.
pub(super) fn download(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    key: &BlobKey,
) -> Result<(BlobDescriptor, Vec<u8>), BlobError> {
    let mut download = tau_client::BlobDownload::new(key.clone());
    while let Some(op) = download.next_op() {
        let is_read = matches!(op, BlobOp::Read { .. });
        let is_close = matches!(op, BlobOp::Close { .. });
        let value = match rpc(h, sink, op) {
            Ok(value) => value,
            Err(error) => {
                if is_read && let Some(close) = download.close_op() {
                    let _ = rpc(h, sink, close);
                }
                return Err(error);
            }
        };
        if let Err(error) = download.accept(value) {
            if !is_close && let Some(close) = download.close_op() {
                assert_eq!(rpc(h, sink, close), Ok(BlobValue::Done));
            }
            return Err(error);
        }
    }
    let descriptor = download.descriptor().expect("completed descriptor").clone();
    Ok((descriptor, download.into_bytes()?))
}

use super::*;
use crate::{BlobDescriptor, BlobHasher};

/// Independently framed UTF-8 vectors pin the deterministic CBOR map and the
/// digest of the same payload across arbitrary chunk boundaries.
#[test]
fn canonical_framing_matches_independent_vectors() {
    for (name, mime, expected) in [
        (
            None,
            None,
            "4a0d4991f3821b578d22b80ccf4288da73e7139241b2037fc17061961ab11a03",
        ),
        (
            None,
            Some("text/plain"),
            "e4d60d1158d68984565c7ed8c00e97ccb363b0287088c396d8665890fdab1c14",
        ),
        (
            Some(""),
            None,
            "16f7be7668734854e030a32bc239c1217234bc6b313a0c205fb12e5cff002dcb",
        ),
        (
            Some("é.txt"),
            Some("text/plain"),
            "86484fd11ba2885c1721ec454b64de110c3629586e716f71408a0fbf6456df2a",
        ),
    ] {
        let identity = BlobIdentity::metadata(name.map(str::to_owned), mime.map(str::to_owned))
            .expect("fixture");
        assert_eq!(identity.digest(b"payload").to_hex().as_str(), expected);
        let mut incremental = BlobHasher::begin(name, mime).expect("valid metadata");
        incremental.update(b"pay");
        incremental.update(b"");
        incremental.update(b"load");
        assert_eq!(incremental.finish().as_str(), &expected[..24]);
    }
}

/// Distinct metadata, schemes and payloads do not alias.
#[test]
fn canonical_framing_is_unambiguous() {
    let identity = BlobIdentity::metadata(Some("é.txt".into()), Some("text/plain".into()))
        .expect("valid Unicode filename identity");
    let identities = [
        identity,
        BlobIdentity::LegacyPayload,
        BlobIdentity::anonymous(),
        BlobIdentity::metadata(Some("".into()), None).expect("empty filename is valid metadata"),
        BlobIdentity::metadata(None, Some("".into())).expect("empty MIME type is valid metadata"),
        BlobIdentity::metadata(Some("ab".into()), Some("c".into()))
            .expect("valid first framing-collision fixture"),
        BlobIdentity::metadata(Some("a".into()), Some("bc".into()))
            .expect("valid second framing-collision fixture"),
    ];
    let digests: std::collections::BTreeSet<_> = identities
        .iter()
        .map(|identity| identity.digest(b"payload").to_hex().to_string())
        .collect();
    assert_eq!(digests.len(), identities.len());
    assert_ne!(
        identities[0].digest(b"payload"),
        identities[0].digest(b"payloaD")
    );
}

/// Deserialization cannot bypass shared metadata bounds; omitted historical
/// descriptors retain the original raw-payload hash scheme.
#[test]
fn metadata_bounds_and_legacy_descriptors_survive_serialization() {
    let oversized = "é".repeat(128);
    assert!(BlobHasher::begin(None, Some(&oversized)).is_err());
    for scheme in ["MetadataV1", "MetadataV2"] {
        let wire = serde_json::json!({(scheme): {"filename": oversized, "mime_type": null}});
        assert!(serde_json::from_value::<BlobIdentity>(wire).is_err());
    }
    let identity = BlobIdentity::metadata(Some("x".repeat(255)), Some("text/plain".into()))
        .expect("maximum-length filename is valid metadata");
    assert_eq!(
        serde_json::from_value::<BlobIdentity>(
            serde_json::to_value(&identity).expect("serialize maximum-length identity")
        )
        .expect("deserialize maximum-length identity"),
        identity
    );
    let descriptor = BlobDescriptor::from_bytes(b"old", BlobIdentity::LegacyPayload)
        .expect("construct legacy blob descriptor");
    let mut json = serde_json::to_value(&descriptor).expect("serialize legacy descriptor");
    json.as_object_mut()
        .expect("descriptor serializes as an object")
        .remove("identity");
    let restored: BlobDescriptor =
        serde_json::from_value(json).expect("deserialize descriptor without identity");
    assert_eq!(restored, descriptor);
    restored
        .verify(b"old")
        .expect("legacy descriptor verifies original payload");
}

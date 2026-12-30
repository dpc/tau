use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};

use zstd::stream::write::Encoder;

use super::*;

/// Round trips nested, empty, binary and executable source files privately;
/// source metadata and insertion order do not change encoding. Independent
/// standard zstd/tar readers can consume the stored original without a wrapper.
#[test]
fn roundtrip_is_private_and_repeatable() {
    let source = tempfile::tempdir().expect("private source");
    fs::write(source.path().join("zero"), []).expect("empty fixture");
    fs::create_dir(source.path().join("nested")).expect("nested directory");
    fs::write(source.path().join("nested/data"), [0, 255, 1]).expect("binary fixture");
    fs::create_dir(source.path().join("empty")).expect("empty directory");
    let bytes = pack(source.path(), Limits::default(), || false).expect("encode directory");
    assert!(is_zstd(&bytes));
    let tar = zstd::stream::decode_all(&bytes[..]).expect("standard zstd decoder");
    let paths = tar::Archive::new(&tar[..])
        .entries()
        .expect("standard tar reader")
        .map(|entry| {
            entry
                .expect("valid tar member")
                .path()
                .expect("valid member path")
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        ["empty", "nested", "nested/data", "zero"].map(std::path::PathBuf::from)
    );

    let reordered = tempfile::tempdir().expect("second source");
    fs::create_dir(reordered.path().join("empty")).expect("empty directory");
    fs::create_dir(reordered.path().join("nested")).expect("nested directory");
    fs::write(reordered.path().join("nested/data"), [0, 255, 1]).expect("binary fixture");
    fs::write(reordered.path().join("zero"), []).expect("empty fixture");
    fs::set_permissions(
        reordered.path().join("nested/data"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("change source permissions");
    assert_eq!(
        bytes,
        pack(reordered.path(), Limits::default(), || false).expect("encode reordered tree")
    );
    let decoded = unpack(&bytes, Limits::default(), || false).expect("extract valid bundle");
    assert_eq!(
        fs::read(decoded.path().join("nested/data")).expect("imported bytes"),
        [0, 255, 1]
    );
    assert!(decoded.path().join("empty").is_dir());
    assert_eq!(
        fs::metadata(decoded.path().join("nested/data"))
            .expect("imported metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(decoded.path())
            .expect("imported root")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

/// Enforces exact aggregate and encoded-byte boundaries in both directions.
#[test]
fn byte_limits_and_cancellation() {
    let source = tempfile::tempdir().expect("private source");
    fs::write(source.path().join("a"), [1; 400]).expect("first member");
    fs::write(source.path().join("b"), [2; 624]).expect("second member");
    let mut limits = Limits {
        expanded_bytes: 1024,
        ..Limits::default()
    };
    let bytes = pack(source.path(), limits, || false).expect("encode at expanded limit");
    limits.stored_bytes = bytes.len() as u64;
    assert_eq!(
        bytes,
        pack(source.path(), limits, || false).expect("encode at stored limit")
    );
    unpack(&bytes, limits, || false).expect("extract at both limits");
    limits.stored_bytes -= 1;
    let stored = SizeLimitExceeded {
        kind: SizeLimitKind::Stored,
        limit_bytes: limits.stored_bytes,
        observed_bytes: bytes.len() as u64,
        at_least: true,
    };
    let error = pack(source.path(), limits, || false).expect_err("compressed output over limit");
    assert_eq!(size_error(&error), &stored);
    let error = unpack(&bytes, limits, || false).expect_err("compressed input over limit");
    assert_eq!(
        size_error(&error),
        &SizeLimitExceeded {
            at_least: false,
            ..stored
        }
    );
    limits = Limits {
        expanded_bytes: 1023,
        ..Limits::default()
    };
    let expected = SizeLimitExceeded {
        kind: SizeLimitKind::Expanded,
        limit_bytes: 1023,
        observed_bytes: 1024,
        at_least: true,
    };
    let error = pack(source.path(), limits, || false).expect_err("expanded source over limit");
    assert_eq!(size_error(&error), &expected);
    let error = unpack(&bytes, limits, || false).expect_err("expanded archive over limit");
    assert_eq!(size_error(&error), &expected);
    assert!(pack(source.path(), Limits::default(), || true).is_err());
    assert!(unpack(&bytes, Limits::default(), || true).is_err());
}

fn size_error(error: &std::io::Error) -> &SizeLimitExceeded {
    error
        .get_ref()
        .and_then(|cause| cause.downcast_ref())
        .unwrap_or_else(|| panic!("expected a typed byte-limit error, got {error:?}"))
}

/// Excess zero padding uses the complete tar stream bound, not the expanded
/// regular-file budget. The decoder probes one byte past the exact cap.
#[test]
fn padded_tar_reports_the_decoded_stream_limit() {
    let limits = Limits {
        stored_bytes: 1024,
        expanded_bytes: 37,
    };
    let stream_bytes = 16 * 1024 * 1024 + 37;
    let mut padded_tar = vec![0; stream_bytes];
    let bytes = zstd::stream::encode_all(&padded_tar[..], 3).expect("compress empty padded tar");
    unpack(&bytes, limits, || false).expect("accept padding up to the stream limit");

    padded_tar.extend([0; 2]);
    let bytes = zstd::stream::encode_all(&padded_tar[..], 3).expect("compress oversized padding");
    let error = unpack(&bytes, limits, || false).expect_err("reject padding past the stream limit");
    assert_eq!(
        size_error(&error),
        &SizeLimitExceeded {
            kind: SizeLimitKind::Stream,
            limit_bytes: stream_bytes as u64,
            observed_bytes: stream_bytes as u64 + 1,
            at_least: true,
        }
    );
}

/// Symlink traversal is forbidden for both the selected root and its members.
#[test]
fn rejects_export_links() {
    let source = tempfile::tempdir().expect("private source");
    let outside = tempfile::tempdir().expect("outside root");
    symlink(outside.path(), source.path().join("link")).expect("source symlink");
    assert!(pack(source.path(), Limits::default(), || false).is_err());
    assert!(pack(&source.path().join("link"), Limits::default(), || false).is_err());
    for suffix in ["link/", "link/.", "link/./"] {
        assert!(pack(&source.path().join(suffix), Limits::default(), || false).is_err());
    }
}

/// Truncated frames, appended bytes, concatenated frames and checksum
/// corruption cannot pass full extraction.
#[test]
fn rejects_malformed_frames() {
    let source = tempfile::tempdir().expect("private source");
    let bytes = pack(source.path(), Limits::default(), || false).expect("valid bundle");
    for size in 0..bytes.len() {
        assert!(unpack(&bytes[..size], Limits::default(), || false).is_err());
    }
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(unpack(&bad, Limits::default(), || false).is_err());
    bad = [bytes.as_slice(), bytes.as_slice()].concat();
    assert!(unpack(&bad, Limits::default(), || false).is_err());
    bad = bytes.clone();
    *bad.last_mut().expect("nonempty frame") ^= 1;
    assert!(unpack(&bad, Limits::default(), || false).is_err());
}

fn bundle(entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, kind) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_path(path).expect("fixture path");
        header.set_entry_type(*kind);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        builder
            .append(&header, std::io::empty())
            .expect("fixture tar entry");
    }
    let tar = builder.into_inner().expect("finish tar");
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, 3).expect("zstd encoder");
    encoder.write_all(&tar).expect("compress tar");
    encoder.finish().expect("finish frame");
    bytes
}

/// Imported archive permissions never make extracted paths executable or
/// shared.
#[test]
fn extraction_ignores_permissive_archive_modes() {
    let bytes = bundle(&[
        ("nested", tar::EntryType::Directory),
        ("nested/file", tar::EntryType::Regular),
    ]);
    let decoded = unpack(&bytes, Limits::default(), || false).expect("extract standard bundle");
    for (path, mode) in [("nested", 0o700), ("nested/file", 0o600)] {
        let actual = fs::metadata(decoded.path().join(path))
            .expect("extracted member")
            .permissions()
            .mode();
        assert_eq!(actual & 0o7777, mode, "{path}");
    }
}

/// Raw iteration prevents tar link, sparse and metadata interpretation;
/// duplicate paths and file/directory collisions cannot overwrite a previously
/// created file.
#[test]
fn rejects_unsupported_members_and_collisions() {
    for kind in [
        tar::EntryType::Symlink,
        tar::EntryType::Link,
        tar::EntryType::Fifo,
        tar::EntryType::GNUSparse,
        tar::EntryType::XGlobalHeader,
    ] {
        let bytes = bundle(&[("bad", kind)]);
        assert!(unpack(&bytes, Limits::default(), || false).is_err());
    }
    for entries in [
        vec![
            ("same", tar::EntryType::Regular),
            ("same", tar::EntryType::Regular),
        ],
        vec![
            ("same", tar::EntryType::Regular),
            ("same/child", tar::EntryType::Regular),
        ],
        vec![("back\\slash", tar::EntryType::Regular)],
        vec![("C:prefix", tar::EntryType::Regular)],
    ] {
        assert!(unpack(&bundle(&entries), Limits::default(), || false).is_err());
    }
}

/// Compression cannot evade the logical size budget; the default intentionally
/// permits directories larger than the former 16 MiB original-byte ceiling.
#[test]
fn substantial_compressed_directory_obeys_expanded_limit() {
    let source = tempfile::tempdir().expect("private source");
    let file = fs::File::create(source.path().join("large")).expect("large source");
    file.set_len(32 * 1024 * 1024).expect("exact expanded size");
    let bytes = pack(source.path(), Limits::default(), || false).expect("encode large source");
    assert!(bytes.len() < 1024 * 1024);
    let decoded = unpack(&bytes, Limits::default(), || false).expect("extract large source");
    assert_eq!(
        fs::metadata(decoded.path().join("large"))
            .expect("expanded metadata")
            .len(),
        32 * 1024 * 1024
    );
    file.set_len(32 * 1024 * 1024 + 1)
        .expect("over-limit source size");
    assert!(pack(source.path(), Limits::default(), || false).is_err());
}

/// Path validation rejects traversal before touching any path outside staging,
/// including absolute, parent, empty, platform-prefixed and overdeep names.
#[test]
fn unsafe_paths_are_rejected() {
    for path in [
        "/absolute",
        "../parent",
        "a/../parent",
        "./dot",
        "a//b",
        "a/",
        "C:drive",
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        header.set_mode(0o600);
        header.set_entry_type(tar::EntryType::Regular);
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        let mut tar = header.as_bytes().to_vec();
        tar.extend_from_slice(&[0; 1024]);
        let bytes = zstd::stream::encode_all(&tar[..], 3).expect("compress malicious tar");
        assert!(
            unpack(&bytes, Limits::default(), || false).is_err(),
            "{path}"
        );
    }
    assert!(
        check_path(
            &std::iter::repeat_n("a", MAX_DEPTH + 1)
                .collect::<Vec<_>>()
                .join("/")
        )
        .is_err()
    );
}

/// Empty directories remain valid standard archives; corrupt tar headers cannot
/// pass directory extraction even when their compressed framing is valid.
#[test]
fn empty_directories_and_corrupt_tar_headers() {
    let source = tempfile::tempdir().expect("empty directory fixture");
    let empty = pack(source.path(), Limits::default(), || false).expect("encode empty directory");
    assert!(is_zstd(&empty));
    let extracted = unpack(&empty, Limits::default(), || false).expect("decode empty directory");
    assert_eq!(
        fs::read_dir(extracted.path())
            .expect("extracted directory")
            .count(),
        0
    );

    let good = bundle(&[("data", tar::EntryType::Regular)]);
    let mut tar = zstd::stream::decode_all(&good[..]).expect("standard archive decoder");
    tar[148] ^= 1;
    let corrupt = zstd::stream::encode_all(&tar[..], 3).expect("compress corrupt tar");
    assert!(is_zstd(&corrupt));
    assert!(unpack(&corrupt, Limits::default(), || false).is_err());
}

/// Thousands of empty members still consume finite entry and metadata budgets.
#[test]
fn entry_count_is_bounded() {
    let names = (0..=MAX_ENTRIES)
        .map(|i| format!("f{i}"))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| (name.as_str(), tar::EntryType::Regular))
        .collect::<Vec<_>>();
    assert!(unpack(&bundle(&entries), Limits::default(), || false).is_err());
}

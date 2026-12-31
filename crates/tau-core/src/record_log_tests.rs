use std::io::{self, ErrorKind, Read};

use serde::ser::Error as _;
use serde::{Serialize, Serializer};

use super::{encoded_size_with_limit, read_record_length};

/// Retries interruptions without losing the distinction between EOF, a torn
/// header, and another I/O error.
#[test]
fn record_length_retries_interrupted_initial_reads() {
    struct Interrupted<'a> {
        /// Number of interruptions before returning the fixture result.
        remaining: usize,
        /// Input or error returned after the interruptions.
        input: Result<&'a [u8], ErrorKind>,
    }

    impl Read for Interrupted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining > 0 {
                self.remaining -= 1;
                return Err(ErrorKind::Interrupted.into());
            }
            match &mut self.input {
                Ok(input) => input.read(buf),
                Err(kind) => Err((*kind).into()),
            }
        }
    }

    fn interrupted(input: Result<&[u8], ErrorKind>) -> impl Read + '_ {
        Interrupted {
            remaining: 2,
            input,
        }
    }

    let length = 0x12_3456_u64;
    let header = length.to_le_bytes();
    let mut complete = interrupted(Ok(&header));
    assert_eq!(
        read_record_length(&mut complete).expect("read complete header after interruptions"),
        Some(length)
    );

    let mut empty = interrupted(Ok(&[]));
    assert_eq!(
        read_record_length(&mut empty).expect("read clean EOF after interruptions"),
        None
    );

    let mut truncated = interrupted(Ok(&header[..3]));
    assert_eq!(
        read_record_length(&mut truncated)
            .expect_err("reject truncated header after interruptions")
            .kind(),
        ErrorKind::UnexpectedEof
    );

    let mut failed = interrupted(Err(ErrorKind::PermissionDenied));
    assert_eq!(
        read_record_length(&mut failed)
            .expect_err("propagate a non-interruption error")
            .kind(),
        ErrorKind::PermissionDenied
    );
}

/// Confirms an exact CBOR byte limit admits the record but one fewer byte
/// rejects it.
#[test]
fn encoded_size_respects_exact_byte_boundary() {
    let value = "bounded record";
    let mut encoded = Vec::new();
    tau_proto::encode_message(&mut encoded, &value).expect("encode bounded record fixture");
    let actual = encoded.len() as u64;
    assert_eq!(encoded_size_with_limit(&value, actual), Some(actual));
    assert_eq!(encoded_size_with_limit(&value, actual - 1), None);
}

/// Confirms encoder failures cannot be mistaken for valid record lengths.
#[test]
fn encoded_size_rejects_serialization_failure() {
    struct Failing;
    impl Serialize for Failing {
        fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(S::Error::custom("deliberate failure"))
        }
    }
    assert_eq!(encoded_size_with_limit(&Failing, u64::MAX), None);
}

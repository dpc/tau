//! Encoding boundary for typed version-zero provider Secret records.

use std::io;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Match the Secret whole-file limit even for setup inspection.
const MAX_BYTES: usize = 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid provider credential")
}

/// Serialize a typed credential for publication, discarding parser details.
pub fn encode(record: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    ciborium::into_writer(record, &mut bytes).map_err(|_| invalid())?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

/// Runtime readers accept exactly one CBOR map, never a positional struct.
pub fn decode<T: DeserializeOwned>(mut bytes: &[u8]) -> io::Result<T> {
    if bytes.len() > MAX_BYTES || !matches!(bytes.first(), Some(0xa0..=0xbf)) {
        return Err(invalid());
    }
    let record = ciborium::from_reader(&mut bytes).map_err(|_| invalid())?;
    if !bytes.is_empty() {
        return Err(invalid());
    }
    Ok(record)
}

/// Only legacy JSON objects qualify for one-way conversion.
pub fn is_legacy(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_BYTES && bytes.trim_ascii_start().starts_with(b"{")
}

/// Read for setup inspection or conversion only. Refresh must use [decode]
/// so an encoding-only CAS can never compete with token rotation.
pub fn inspect<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    if is_legacy(bytes) {
        serde_json::from_slice(bytes).map_err(|_| invalid())
    } else {
        decode(bytes)
    }
}

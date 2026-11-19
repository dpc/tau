//! Read-only age hints for retention, independent of transcript replay.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tau_proto::UnixMicros;

use crate::record_log::{MAX_RECORD_BYTES, read_record_length};

/// Find the latest recognizable timestamp in a locked, regular journal opened
/// at its start. Unknown payloads and unframed tails provide no age hint. Never
/// repair the journal or its derived checkpoint; filesystem errors are
/// retryable.
pub fn latest_agent_record_timestamp(file: &File) -> io::Result<Option<SystemTime>> {
    #[derive(Deserialize)]
    struct RecordTime {
        recorded_at: UnixMicros,
    }

    let mut remaining = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut payload = Vec::new();
    let mut latest = None;
    while 8 <= remaining {
        let length = read_record_length(&mut reader)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "journal changed"))?;
        remaining -= 8;
        if remaining < length {
            break; // Incomplete or unrecognizable framing at the observed EOF.
        }
        remaining -= length;
        if MAX_RECORD_BYTES < length {
            reader.seek_relative(i64::try_from(length).map_err(io::Error::other)?)?;
            continue;
        }
        payload.resize(length as usize, 0);
        reader.read_exact(&mut payload)?;
        if let Ok(record) = tau_proto::decode_message_from_slice::<RecordTime>(&payload) {
            latest = latest.max(Some(record.recorded_at.get()));
        }
    }
    latest
        .map(|micros| {
            UNIX_EPOCH
                .checked_add(Duration::from_micros(micros))
                .ok_or_else(|| io::Error::other("timestamp overflow"))
        })
        .transpose()
}

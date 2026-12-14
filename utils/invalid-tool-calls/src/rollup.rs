use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use jiff::Timestamp;
use jiff::civil::Date;
use serde::Serialize;
use serde_json::{Value, json};

use crate::marker::{Kind, Log, Mode, read_log};
use crate::source::Source;

pub(crate) const LOG_PATH: &str = "logs/tau-harness.log";

/// Counts summarized across the given scope, without correlation keys.
#[derive(Default)]
pub(crate) struct Counts {
    /// Number of distinct references, counted separately in each session.
    pub(crate) affected: usize,
    /// Number of valid rows in each marker bucket.
    pub(crate) buckets: BTreeMap<Kind, u64>,
}

#[derive(Serialize)]
struct Bucket {
    /// Marker layer.
    layer: &'static str,
    /// Startup mode.
    mode: Mode,
    /// Rejection reason.
    reason: &'static str,
    /// Rejection attempts, including duplicate lines.
    attempts: u64,
}

impl Counts {
    /// Fold an outer reference and all its attempts into the report once.
    pub(crate) fn add(&mut self, kinds: &BTreeMap<Kind, u64>) {
        self.affected += 1;
        for (key, count) in kinds {
            *self.buckets.entry(*key).or_default() += count;
        }
    }

    /// Output frequency-ranked, content-free counts.
    pub(crate) fn report(&self) -> Value {
        let mut buckets: Vec<_> = self
            .buckets
            .iter()
            .map(|(&kind, &attempts)| Bucket {
                layer: kind.layer(),
                mode: kind.mode,
                reason: kind.reason(),
                attempts,
            })
            .collect();
        buckets.sort_by_key(|bucket| std::cmp::Reverse(bucket.attempts));
        json!({
            "observed_rejections": self.buckets.values().sum::<u64>(),
            "affected_outer_refs": self.affected,
            "buckets": buckets,
        })
    }
}

pub(crate) fn count(log: &Log) -> Counts {
    let mut counts = Counts::default();
    for kinds in log.attempts.values() {
        counts.add(kinds);
    }
    counts
}

pub(crate) fn weekly(root: &Path, from: Date, until: Date) -> Result<Value, String> {
    let as_timestamp = |date: Date| {
        format!("{date}T00:00:00Z")
            .parse::<Timestamp>()
            .map_err(|e| e.to_string())
    };
    let window = Some((as_timestamp(from)?, as_timestamp(until)?));
    let mut counts = Counts::default();
    let (mut read, mut missing, mut skipped, mut errors, mut malformed) = (0, 0, 0, 0, 0);
    for entry in
        fs::read_dir(root).map_err(|err| format!("cannot read sessions directory: {err}"))?
    {
        let entry = match entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?))) {
            Ok((name, ty)) if ty.is_dir() => name,
            Ok((_, ty)) if ty.is_symlink() => {
                skipped += 1;
                continue;
            }
            Ok(_) => continue,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let log = read_log(root, &Path::new(&entry).join(LOG_PATH), window);
        match log.source {
            Source::Missing => missing += 1,
            Source::SkippedNonRegular => skipped += 1,
            Source::ReadError => errors += 1,
            Source::Read => read += 1,
            Source::NotSelected => unreachable!("weekly scans each selected session"),
        }
        malformed += log.malformed;
        for kinds in log.attempts.values() {
            counts.add(kinds);
        }
    }
    Ok(json!({
        "from_utc": from.to_string(),
        "until_utc_exclusive": until.to_string(),
        "coverage": {
            "logs_read": read,
            "missing_logs": missing,
            "skipped_non_regular": skipped,
            "read_errors": errors,
            "malformed_marker_lines": malformed,
            "instrumentation": "unverified",
            "evidence": if read == 0 && counts.affected == 0 { "unavailable" }
                        else if counts.affected == 0 { "none_observed" }
                        else { "observed" },
        },
        "session_markers": counts.report(),
    }))
}

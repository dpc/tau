use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::source::{self, Source};

const TARGET: &str = "INFO tau_harness::invalid_tool_call";

/// Exact provider declaration and item index; never the provider's display ID.
#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(try_from = "RawCallRef")]
pub(crate) struct CallRef {
    /// Lowercase hexadecimal declaration identity.
    declaration: String,
    /// Zero-based item in the provider response.
    item_index: u32,
}

#[derive(Deserialize)]
struct RawCallRef {
    /// Candidate declaration identity.
    declaration: String,
    /// Candidate item index.
    item_index: u32,
}

impl TryFrom<RawCallRef> for CallRef {
    type Error = &'static str;

    fn try_from(raw: RawCallRef) -> Result<Self, Self::Error> {
        if raw.declaration.len() != 32
            || !raw
                .declaration
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid declaration reference");
        }
        Ok(Self {
            declaration: raw.declaration,
            item_index: raw.item_index,
        })
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    ExecOnly,
    Traditional,
    Hybrid,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Rejection {
    OuterSchema,
    OuterAbsent,
    OuterNestedOnly,
    NestedSchema,
    NestedAbsent,
    NestedPatchShape,
    NestedCancelSelector,
    NestedBadName,
}

/// Fixed marker dimensions safe to report in aggregate.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Kind {
    /// Startup codemode setting.
    pub(crate) mode: Mode,
    /// Typed contract rejection and its allowed layer.
    rejection: Rejection,
}

impl Kind {
    /// Whether the marker identifies a nested call's parent rather than its own
    /// declaration.
    pub(crate) fn is_nested(self) -> bool {
        !matches!(
            self.rejection,
            Rejection::OuterSchema | Rejection::OuterAbsent | Rejection::OuterNestedOnly
        )
    }

    /// Stable report label for the layer.
    pub(crate) fn layer(self) -> &'static str {
        if self.is_nested() { "nested" } else { "outer" }
    }

    /// Stable report label for the typed reason.
    pub(crate) fn reason(self) -> &'static str {
        match self.rejection {
            Rejection::OuterSchema | Rejection::NestedSchema => "schema",
            Rejection::OuterAbsent | Rejection::NestedAbsent => "absent_from_snapshot",
            Rejection::OuterNestedOnly => "nested_only",
            Rejection::NestedPatchShape => "patch_shape",
            Rejection::NestedCancelSelector => "cancel_selector",
            Rejection::NestedBadName => "bad_name",
        }
    }
}

/// Best-effort evidence from a single session log.
#[derive(Default)]
pub(crate) struct Log {
    /// Every valid scoped marker, retaining multiplicity per outer reference.
    pub(crate) attempts: BTreeMap<CallRef, BTreeMap<Kind, u64>>,
    /// Candidate marker lines with an invalid version, shape or boundary.
    pub(crate) malformed: u64,
    /// File coverage; a read error may still leave accepted earlier rows.
    pub(crate) source: Source,
}

fn parse(message: &str) -> Option<(CallRef, Kind)> {
    let mut fields = message.split(':');
    let ("invalid_tool_call_v1", Some(layer), Some(mode), Some(reason)) =
        (fields.next()?, fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    let rejection = match (layer, reason) {
        ("outer", "schema") => Rejection::OuterSchema,
        ("outer", "absent_from_snapshot") => Rejection::OuterAbsent,
        ("outer", "nested_only") => Rejection::OuterNestedOnly,
        ("nested", "schema") => Rejection::NestedSchema,
        ("nested", "absent_from_snapshot") => Rejection::NestedAbsent,
        ("nested", "patch_shape") => Rejection::NestedPatchShape,
        ("nested", "cancel_selector") => Rejection::NestedCancelSelector,
        ("nested", "bad_name") => Rejection::NestedBadName,
        _ => return None,
    };
    let mode = match mode {
        "exec_only" => Mode::ExecOnly,
        "traditional" => Mode::Traditional,
        "hybrid" => Mode::Hybrid,
        _ => return None,
    };
    let declaration = fields.next()?;
    let index = fields.next()?;
    if fields.next().is_some() || index.len() > 10 || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let call = CallRef::try_from(RawCallRef {
        declaration: declaration.into(),
        item_index: index.parse().ok()?,
    })
    .ok()?;
    Some((call, Kind { mode, rejection }))
}

/// Scan only the exact tracing target and level, optionally limiting marker
/// timestamps.
pub(crate) fn read_log(root: &Path, path: &Path, window: Option<(Timestamp, Timestamp)>) -> Log {
    let mut output = Log::default();
    let mut input = match source::open(root, path) {
        Ok(file) => BufReader::new(file),
        Err(source) => {
            output.source = source;
            return output;
        }
    };
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match input.read_until(b'\n', &mut bytes) {
            Ok(0) => {
                output.source = Source::Read;
                return output;
            }
            Ok(_) => {}
            Err(_) => {
                output.source = Source::ReadError;
                return output;
            }
        }
        let Some(space) = bytes.iter().position(|b| *b == b' ') else {
            continue;
        };
        let after_time = bytes[space..].trim_ascii_start();
        let Some(suffix) = after_time.strip_prefix(TARGET.as_bytes()) else {
            continue;
        };
        if !matches!(suffix, b"" | b"\n" | b"\r\n")
            && (!suffix.starts_with(b":") || suffix.starts_with(b"::"))
        {
            continue;
        }
        let timestamp = str::from_utf8(&bytes[..space])
            .ok()
            .filter(|at| at.ends_with('Z') && at.contains('T'))
            .and_then(|at| at.parse::<Timestamp>().ok());
        if let (Some(at), Some((from, until))) = (timestamp, window)
            && (at < from || until <= at)
        {
            continue;
        }
        let marker = timestamp.and_then(|_| {
            let line = str::from_utf8(suffix.strip_prefix(b": ")?)
                .ok()?
                .strip_suffix('\n')?;
            parse(line.strip_suffix('\r').unwrap_or(line))
        });
        if let Some((call, kind)) = marker {
            *output
                .attempts
                .entry(call)
                .or_default()
                .entry(kind)
                .or_default() += 1;
        } else {
            output.malformed += 1;
        }
    }
}

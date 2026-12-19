//! Presentation only: never infer retry authority or cadence from these fields.

use serde_json::{Map, Value};

/// Bounded retry diagnosis built solely from closed labels and MiB counts.
#[derive(Debug)]
pub struct RetryDetail(String);

impl RetryDetail {
    /// Return the single-line diagnosis for the initiating prompt.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn from_http(body: &str) -> Option<Self> {
        let body: Value = serde_json::from_str(body).ok()?;
        Self::from_error(body.get("error")?.as_object()?)
    }

    pub(super) fn from_error(error: &Map<String, Value>) -> Option<Self> {
        if error.get("code")?.as_str()? != "gpu_vram_busy" {
            return None;
        }
        let mib = |key: &str| u32::try_from(error.get(key)?.as_u64()?).ok();
        let mut reasons = Vec::new();
        if let (Some(other), Some(limit)) = (mib("other_vram_mib"), mib("limit_mib")) {
            reasons.push(format!(
                "other workloads use {other} MiB of VRAM (limit {limit} MiB)"
            ));
        }
        let kind = match error.get("memory_kind").and_then(Value::as_str) {
            Some("vram") => Some("VRAM"),
            Some("visible_vram") => Some("visible VRAM"),
            Some("gtt") => Some("GTT"),
            _ => None,
        };
        if let (Some(kind), Some(free), Some(required)) =
            (kind, mib("free_mib"), mib("required_mib"))
        {
            let mut capacity = format!("{free} MiB {kind} free, {required} MiB required");
            if let Some(headroom) = mib("headroom_mib") {
                capacity.push_str(&format!(" (including {headroom} MiB headroom)"));
            }
            reasons.push(capacity);
        }
        Some(Self(if reasons.is_empty() {
            "GPU memory busy".to_owned()
        } else {
            format!("GPU memory busy: {}", reasons.join("; "))
        }))
    }
}

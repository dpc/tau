//! Closed provider-reported scalar schema; provider IDs never leave memory.

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde_json::json;
use tau_provider::debug_capture_writer::{ProviderDebugCapture, ProviderDebugCaptureClass};

use super::{EVENT_TYPE, Window, valid_id};

#[derive(Deserialize)]
struct Event {
    /// Checked independently of reader selection.
    #[serde(rename = "type")]
    kind: String,
    /// Only named fields are retained; duplicate identity keys fail decoding.
    #[serde(deserialize_with = "metrics_object")]
    timing_metrics: Metrics,
}

/// Serde structs can also be positional arrays. The upstream identity must be
/// a named member of the actual metrics object, never a positional value.
fn metrics_object<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Metrics, D::Error> {
    struct Object;
    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Metrics;
        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            fmt.write_str("timing metrics object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            Metrics::deserialize(MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object)
}

#[derive(Deserialize)]
pub(super) struct Metrics {
    /// Used only for exact matching against an accepted terminal.
    pub(super) response_id: String,
    /// Only the known logical-turn scope is eligible.
    timing_scope: String,
    /// Reported time before inference in milliseconds.
    pre_inference_ms: Option<f64>,
    /// Maximum engine queue delay in milliseconds.
    engine_queue_max_ms: Option<f64>,
    /// First sampled message time to first token in milliseconds.
    first_sampled_message_ttft_ms: Option<f64>,
    /// Total tool pause in milliseconds, not local tool runtime.
    client_tool_pause_total_ms: Option<f64>,
    /// Total upstream logical-turn time in seconds.
    total_turn_time_s: Option<f64>,
    /// Number of engine calls in the upstream aggregate.
    num_engine_calls: Option<u64>,
}

pub(super) fn parse(raw: &str) -> Option<Metrics> {
    let event: Event = serde_json::from_str(raw).ok()?;
    let m = event.timing_metrics;
    (event.kind == EVENT_TYPE && m.timing_scope == "logical_turn" && valid_id(&m.response_id))
        .then_some(m)
}

impl Metrics {
    pub(super) fn capture(&self, window: &Window) -> ProviderDebugCapture {
        let nonnegative = |n: Option<f64>| n.filter(|n| n.is_finite() && *n >= 0.0);
        let record = json!({
            "schema": "tau.codex_reported_timing", "schema_version": 1,
            "logical_attempt": window.logical_attempt, "wire_dispatch": window.wire_dispatch,
            "timing_scope": "logical_turn", "provider_reported": {
                "pre_inference_ms": nonnegative(self.pre_inference_ms),
                "engine_queue_max_ms": nonnegative(self.engine_queue_max_ms),
                "first_sampled_message_ttft_ms": nonnegative(self.first_sampled_message_ttft_ms),
                "client_tool_pause_total_ms": nonnegative(self.client_tool_pause_total_ms),
                "total_turn_time_s": nonnegative(self.total_turn_time_s),
                "num_engine_calls": self.num_engine_calls,
            },
        });
        ProviderDebugCapture::new(
            window.session.clone(),
            window.prompt.clone(),
            ProviderDebugCaptureClass::CodexReportedTiming,
            record.to_string().into_bytes(),
        )
    }
}

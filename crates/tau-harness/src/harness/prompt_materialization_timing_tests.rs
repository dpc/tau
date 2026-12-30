use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::prompt_materialization_timing::*;

#[derive(Clone)]
struct TraceWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("trace lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Disabled diagnostics must allocate no timing owner or materialize any
/// prompt-derived count.
#[test]
fn disabled_target_constructs_no_timing_owner() {
    assert!(PrecheckpointMaterializationTiming::enabled().is_none());
}

/// Normal INFO logging must not collect timing data or emit per-prompt
/// diagnostics.
#[test]
fn info_logging_does_not_collect_or_emit_timing() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&bytes);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || TraceWriter(Arc::clone(&writer)))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        reset_diagnostic_work();
        let pre = PrecheckpointMaterializationTiming::enabled();
        assert!(pre.is_none());
        let timing = PromptMaterializationTiming::after_checkpoint(pre);
        assert!(timing.is_none());
        assert!(stage_start(timing.as_ref()).is_none());
        assert_eq!(diagnostic_work(), 0);
    });
    assert!(bytes.lock().expect("trace lock").is_empty());
}

/// The fixed stage enum must remain contiguous and ordered so trace
/// dimensions cannot gain dynamic cardinality.
#[test]
fn stage_schema_is_exact_and_fixed() {
    let stages = [
        MaterializationStage::BranchContext,
        MaterializationStage::ToolsSchema,
        MaterializationStage::FragmentsSkillsContext,
        MaterializationStage::HandlebarsRender,
        MaterializationStage::Accounting,
        MaterializationStage::CopyFanout,
    ];
    assert_eq!(stages.map(MaterializationStage::index), [0, 1, 2, 3, 4, 5]);
}

#[derive(Clone, Default)]
struct TimingEvents(Arc<Mutex<Vec<serde_json::Value>>>);

#[derive(Default)]
struct Fields(serde_json::Map<String, serde_json::Value>);

impl tracing::field::Visit for Fields {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TimingEvents {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "tau_harness::prompt_materialization" {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0.lock().expect("events").push(fields.0.into());
        }
    }
}

fn timing_event(attempt: impl FnOnce()) -> serde_json::Value {
    use tracing_subscriber::prelude::*;

    let events = TimingEvents::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(events.clone()), attempt);
    let mut records = events.0.lock().expect("events");
    assert_eq!(records.len(), 1, "{records:?}");
    let mut record = records.pop().expect("one record");
    for name in ["checkpoint_to_bus_elapsed_us", "residual_us"] {
        assert!(record[name].take().is_u64(), "{name}");
    }
    record
}

/// The enabled diagnostic emits only fixed scalars, keeps pre-checkpoint
/// fields outside the exact post-checkpoint sum, and excludes every class
/// of sensitive production input.
#[test]
fn enabled_trace_is_content_free_and_post_checkpoint_total_is_disjoint() {
    let event = timing_event(|| {
        let mut pre = PrecheckpointMaterializationTiming::enabled().expect("enabled");
        pre.set_runnable_selection(Duration::from_micros(11));
        pre.set_preflight(Duration::from_micros(13));
        let timing = PromptMaterializationTiming::after_checkpoint(Some(pre)).expect("timing");
        for (stage, micros) in [
            (MaterializationStage::BranchContext, 17),
            (MaterializationStage::ToolsSchema, 19),
            (MaterializationStage::FragmentsSkillsContext, 23),
            (MaterializationStage::HandlebarsRender, 29),
            (MaterializationStage::Accounting, 31),
            (MaterializationStage::CopyFanout, 37),
        ] {
            timing.record(stage, Duration::from_micros(micros));
        }
        timing.set_counts(MaterializationCounts {
            tools: 2,
            schema_bytes: 101,
            context_blocks: 3,
            context_items: 5,
            images: 1,
            recipients: 7,
        });
        timing.finish_success();
    });
    assert_eq!(
        event,
        serde_json::json!({
            "message": "content-free prompt materialization timing",
            "result_class": "bus_admitted",
            "checkpoint_to_bus_stage_total_us": 156,
            "checkpoint_to_bus_elapsed_us": null,
            "residual_us": null,
            "runnable_selection_us": 11,
            "preflight_us": 13,
            "branch_context_us": 17,
            "tools_schema_us": 19,
            "fragments_skills_context_us": 23,
            "handlebars_render_us": 29,
            "accounting_us": 31,
            "copy_fanout_us": 37,
            "tool_count": 2,
            "schema_bytes": 101,
            "context_block_count": 3,
            "context_item_count": 5,
            "image_count": 1,
            "recipient_count": 7,
        })
    );
}

/// Dropping incomplete work emits one failure record with only completed
/// disjoint work and no wall-clock threshold assertion.
#[test]
fn incomplete_attempt_emits_one_failure_without_timing_thresholds() {
    let event = timing_event(|| {
        let pre = PrecheckpointMaterializationTiming::enabled().expect("enabled");
        let timing = PromptMaterializationTiming::after_checkpoint(Some(pre)).expect("timing");
        timing.record(
            MaterializationStage::BranchContext,
            Duration::from_micros(7),
        );
    });
    assert_eq!(event["result_class"], "failed_or_stale");
    assert_eq!(event["checkpoint_to_bus_stage_total_us"], 7);
}

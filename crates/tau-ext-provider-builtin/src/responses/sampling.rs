//! Extension-owned public response sampling and delta emission.

use std::collections::BTreeMap;
use std::time as path_std_time;

use crate::output_cost_observation::SamplerObservation;
use crate::report_sink::{ProviderReportSink, SampledReportText};

/// Borrowed cadence and display inputs consumed by the sampler.
pub(super) trait SamplingProgress {
    /// Return cumulative provider response bytes.
    fn response_bytes_received(&self) -> u64;
    /// Return whether semantic timing has qualified.
    fn has_timed_semantic_output(&self) -> bool;
    /// Visit accepted display channels.
    fn visit_display_output(
        &self,
        visit: &mut dyn FnMut(
            u32,
            tau_provider_responses::DisplayOutputKind,
            &str,
            tau_provider_responses::DisplayGeneration,
        ),
    );
}

impl SamplingProgress for tau_provider_responses::AttemptProgressRef<'_> {
    fn response_bytes_received(&self) -> u64 {
        self.response_bytes_received()
    }

    fn has_timed_semantic_output(&self) -> bool {
        self.has_timed_semantic_output()
    }

    fn visit_display_output(
        &self,
        visit: &mut dyn FnMut(
            u32,
            tau_provider_responses::DisplayOutputKind,
            &str,
            tau_provider_responses::DisplayGeneration,
        ),
    ) {
        self.visit_display_output(|output| {
            visit(
                output.output_index,
                output.kind,
                output.text,
                output.generation,
            );
        });
    }
}

impl SamplingProgress for tau_provider_responses::AttemptSuccess {
    fn response_bytes_received(&self) -> u64 {
        self.response_bytes_received
    }

    fn has_timed_semantic_output(&self) -> bool {
        self.has_timed_semantic_output()
    }

    fn visit_display_output(
        &self,
        visit: &mut dyn FnMut(
            u32,
            tau_provider_responses::DisplayOutputKind,
            &str,
            tau_provider_responses::DisplayGeneration,
        ),
    ) {
        self.visit_display_output(|output| {
            visit(
                output.output_index,
                output.kind,
                output.text,
                output.generation,
            );
        });
    }
}

/// Emission cursor for one stable display channel.
struct DisplayCursor {
    /// Accepted replacement generation.
    generation: tau_provider_responses::DisplayGeneration,
    /// Exact emitted prefix retained because public Responses permits
    /// cumulative replacements that can later recover this prefix.
    emitted_prefix: String,
    /// Stop emitting live text after an oversized batch loses this channel.
    frozen: bool,
}

/// Cursor state before an uncommitted delta was materialized.
struct CursorCheckpoint {
    /// Which channel the delta belongs to.
    kind: tau_provider_responses::DisplayOutputKind,
    /// Stable output index of that channel.
    output_index: u32,
    /// Previous accepted replacement generation.
    generation: tau_provider_responses::DisplayGeneration,
    /// Previous length of the emitted prefix.
    bytes: usize,
}

pub(super) const RESPONSE_UPDATE_INTERVAL: std::time::Duration =
    path_std_time::Duration::from_secs(1);

/// Prompt-local cadence and append-delta state for public transient events.
pub(super) struct ResponsesResponseSampler {
    /// Dispatch-origin clock used for elapsed response stats.
    pub(super) dispatch_origin: std::time::Instant,
    /// Last successfully written transient sample.
    pub(super) last_emitted_at: Option<std::time::Instant>,
    /// Stats baseline from the last successfully written sample.
    pub(super) last_sample: tau_proto::ProviderResponseStatsSample,
    /// Whether the first non-empty byte sample already bypassed cadence.
    pub(super) emitted_non_empty: bool,
    /// Immutable elapsed duration captured at the first qualifying parser
    /// state.
    first_semantic_output_elapsed: Option<std::time::Duration>,
    /// Assistant-text emission cursors keyed by stable output index.
    emitted_text: BTreeMap<usize, DisplayCursor>,
    /// Reasoning-text emission cursors keyed by stable output index.
    emitted_reasoning: BTreeMap<usize, DisplayCursor>,
}

impl ResponsesResponseSampler {
    pub(super) fn new() -> Self {
        Self::new_at(path_std_time::Instant::now())
    }

    /// Construct a sampler at an explicit clock instant.
    pub(super) fn new_at(dispatch_origin: std::time::Instant) -> Self {
        Self {
            dispatch_origin,
            last_emitted_at: None,
            last_sample: Default::default(),
            emitted_non_empty: false,
            first_semantic_output_elapsed: None,
            emitted_text: BTreeMap::new(),
            emitted_reasoning: BTreeMap::new(),
        }
    }

    /// Re-anchor sampling and first-semantic timing at the finite backend
    /// request's actual send or frame-enqueue boundary.
    pub(super) fn mark_dispatched(&mut self, dispatched_at: std::time::Instant) {
        if self.last_emitted_at.is_none() {
            self.dispatch_origin = dispatched_at;
        }
    }

    pub(super) fn emit_if_due_from<S: ProviderReportSink>(
        &mut self,
        apid: &tau_proto::AgentPromptId,
        prompt: &tau_proto::AgentPromptCreated,
        progress: &impl SamplingProgress,
        writer: &mut S,
    ) {
        self.emit_from_at(
            apid,
            prompt,
            progress,
            writer,
            path_std_time::Instant::now(),
            false,
        );
    }

    pub(super) fn emit_if_due<S: ProviderReportSink>(
        &mut self,
        apid: &tau_proto::AgentPromptId,
        prompt: &tau_proto::AgentPromptCreated,
        progress: tau_provider_responses::AttemptProgressRef<'_>,
        writer: &mut S,
    ) {
        self.emit_if_due_from(apid, prompt, &progress, writer);
    }

    /// Share the first observation with terminal accounting even when no update
    /// is due.
    fn observe_sample(
        &mut self,
        now: std::time::Instant,
        prompt: &tau_proto::AgentPromptCreated,
        progress: &impl SamplingProgress,
        writer: &mut impl ProviderReportSink,
    ) {
        if self.first_semantic_output_elapsed.is_none() && progress.has_timed_semantic_output() {
            let elapsed = now.saturating_duration_since(self.dispatch_origin);
            self.first_semantic_output_elapsed = Some(elapsed);
            if prompt.operation == tau_proto::PromptOperation::Inference {
                writer.observe_first_semantic(elapsed);
            }
        }
    }

    /// Borrow terminal output for the final delta before durable items move.
    pub(super) fn flush_from<S: ProviderReportSink>(
        &mut self,
        apid: &tau_proto::AgentPromptId,
        prompt: &tau_proto::AgentPromptCreated,
        progress: &impl SamplingProgress,
        writer: &mut S,
    ) {
        self.emit_from_at(
            apid,
            prompt,
            progress,
            writer,
            path_std_time::Instant::now(),
            true,
        );
    }

    /// Observe semantic timing immediately, then materialize only due samples.
    pub(super) fn emit_from_at<S: ProviderReportSink>(
        &mut self,
        apid: &tau_proto::AgentPromptId,
        prompt: &tau_proto::AgentPromptCreated,
        progress: &impl SamplingProgress,
        writer: &mut S,
        now: std::time::Instant,
        terminal: bool,
    ) {
        self.observe_sample(now, prompt, progress, writer);
        let bytes = progress.response_bytes_received();
        if !self.is_due(now, bytes, terminal) {
            return;
        }

        let mut output_cost = SamplerObservation::enabled(terminal);
        let mut deltas = Vec::new();
        let mut checkpoints = Vec::new();
        if prompt.operation != tau_proto::PromptOperation::StandaloneCompaction {
            progress.visit_display_output(&mut |output_index, kind, text, generation| {
                append_delta(
                    &mut deltas,
                    &mut checkpoints,
                    self.cursors(kind),
                    output_index,
                    text,
                    generation,
                    kind,
                );
            });
        }
        let current = tau_proto::ProviderResponseStatsSample {
            response_bytes_received: bytes,
            elapsed_micros: duration_micros(now.saturating_duration_since(self.dispatch_origin)),
        };
        if deltas.is_empty() && current == self.last_sample {
            if let Some(observation) = &mut output_cost {
                observation.count_deltas(&deltas);
            }
            if let Some(observation) = output_cost {
                observation.finish("unchanged");
            }
            return;
        }
        let event = tau_proto::ProviderResponseUpdated {
            agent_prompt_id: apid.clone(),
            agent_id: prompt.agent_id.clone(),
            deltas,
            compaction: None,
            status: None,
            response_stats: Some(tau_proto::ProviderResponseStats {
                current,
                previous: self.last_sample,
                first_semantic_output_elapsed_micros: self
                    .first_semantic_output_elapsed
                    .map(duration_micros),
            }),
            originator: prompt.originator.clone(),
        };
        if let Some(observation) = &mut output_cost {
            observation.count_deltas(&event.deltas);
        }
        let result = writer.send_sampled_report(
            tau_proto::HarnessInputMessage::emit_transient(
                tau_proto::Event::ProviderResponseUpdatedReported(event),
            ),
            output_cost,
        );
        if !matches!(result, Ok(SampledReportText::Retained)) {
            let suppressed = matches!(result, Ok(SampledReportText::Suppressed));
            for checkpoint in checkpoints.into_iter().rev() {
                let cursor = self
                    .cursors(checkpoint.kind)
                    .get_mut(&(checkpoint.output_index as usize))
                    .expect("staged cursor");
                if suppressed {
                    // The harness strips Suppressed. Keep the live text a
                    // prefix until the authoritative terminal replaces it.
                    cursor.frozen = true;
                    cursor.emitted_prefix = String::new();
                } else {
                    cursor.generation = checkpoint.generation;
                    cursor.emitted_prefix.truncate(checkpoint.bytes);
                }
            }
        }
        if result.is_ok() {
            self.last_sample = current;
            self.last_emitted_at = Some(now);
            self.emitted_non_empty |= current.response_bytes_received > 0;
        }
    }

    fn cursors(
        &mut self,
        kind: tau_provider_responses::DisplayOutputKind,
    ) -> &mut BTreeMap<usize, DisplayCursor> {
        match kind {
            tau_provider_responses::DisplayOutputKind::Message => &mut self.emitted_text,
            tau_provider_responses::DisplayOutputKind::Reasoning => &mut self.emitted_reasoning,
        }
    }

    fn is_due(&self, now: std::time::Instant, bytes: u64, terminal: bool) -> bool {
        terminal
            || !self.emitted_non_empty && 0 < bytes
            || self.last_emitted_at.map_or(
                now.saturating_duration_since(self.dispatch_origin) >= RESPONSE_UPDATE_INTERVAL,
                |last| now.saturating_duration_since(last) >= RESPONSE_UPDATE_INTERVAL,
            )
    }
}

fn append_delta(
    out: &mut Vec<tau_proto::ProviderResponseTextDelta>,
    checkpoints: &mut Vec<CursorCheckpoint>,
    cursors: &mut BTreeMap<usize, DisplayCursor>,
    output_index: u32,
    text: &str,
    generation: tau_provider_responses::DisplayGeneration,
    kind: tau_provider_responses::DisplayOutputKind,
) {
    let cursor = cursors
        .entry(output_index as usize)
        .or_insert_with(|| DisplayCursor {
            generation,
            emitted_prefix: String::new(),
            frozen: false,
        });
    if cursor.frozen
        || (cursor.generation != generation && !text.starts_with(&cursor.emitted_prefix))
    {
        return;
    }
    let bytes = cursor.emitted_prefix.len();
    let Some(suffix) = text.get(bytes..).filter(|suffix| !suffix.is_empty()) else {
        return;
    };
    checkpoints.push(CursorCheckpoint {
        kind,
        output_index,
        generation: cursor.generation,
        bytes,
    });
    cursor.generation = generation;
    cursor.emitted_prefix.push_str(suffix);
    out.push(match kind {
        tau_provider_responses::DisplayOutputKind::Reasoning => {
            tau_proto::ProviderResponseTextDelta::ReasoningText {
                output_index,
                kind: tau_proto::ReasoningTextKind::Full,
                text: suffix.to_owned(),
            }
        }
        tau_provider_responses::DisplayOutputKind::Message => {
            tau_proto::ProviderResponseTextDelta::Message {
                output_index,
                text: suffix.to_owned(),
                phase: None,
            }
        }
    });
}

fn duration_micros(duration: std::time::Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

//! Two bounded presentations of the same operator-command reads.

use tau_proto::{OutputOmission, ShellStream, ToolOutput, UiShellCommand};

use super::output_stream::PendingOutput;
use super::{MAX_OUTPUT_BYTES, MAX_OUTPUT_LINES, MAX_SAVED_OUTPUT_BYTES, UserProgressBudget};
use crate::Output;

#[derive(Default)]
pub(super) struct UserCapture {
    /// Prefix of decoded output in read order, shared with the saved artifact.
    raw: String,
    /// Complete decoded byte count, including omitted bytes.
    bytes: usize,
    /// Complete line count excluding a possible unterminated last line.
    newlines: usize,
    /// Whether the last observed byte ended a line.
    ends_with_lf: bool,
    /// Incomplete UTF-8 suffix for each independent pipe.
    carry: [Vec<u8>; 2],
    /// Live endpoint progress has its own bounded budget.
    progress: UserProgressBudget,
    /// Source-labeled tail, only for commands addressed to an agent.
    labeled: Option<PendingOutput>,
}

impl UserCapture {
    /// Start capturing shell output for the selected audience.
    pub(super) fn new(include_in_context: bool) -> Self {
        Self {
            labeled: include_in_context.then(PendingOutput::default),
            ..Self::default()
        }
    }

    /// Decode each pipe separately; present complete characters in observation
    /// order.
    pub(super) fn observe_bytes(&mut self, stream: ShellStream, bytes: &[u8]) -> Option<String> {
        let index = usize::from(stream == ShellStream::Stderr);
        let text = super::output_stream::decode_chunk(&mut self.carry[index], bytes);
        self.observe(stream, &text)
    }

    /// Feed the UI, optional agent capture, and bounded live progress from one
    /// observation.
    pub(super) fn observe(&mut self, stream: ShellStream, chunk: &str) -> Option<String> {
        if chunk.is_empty() {
            return None;
        }
        if self.bytes == self.raw.len() {
            let end = chunk
                .floor_char_boundary((MAX_SAVED_OUTPUT_BYTES - self.raw.len()).min(chunk.len()));
            if self.raw.len() + end > self.raw.capacity()
                && self.raw.capacity() > MAX_SAVED_OUTPUT_BYTES / 2
            {
                self.raw
                    .reserve_exact(MAX_SAVED_OUTPUT_BYTES - self.raw.len());
            }
            self.raw.push_str(&chunk[..end]);
        }
        self.bytes = self.bytes.saturating_add(chunk.len());
        self.newlines = self
            .newlines
            .saturating_add(chunk.bytes().filter(|&b| b == b'\n').count());
        self.ends_with_lf = chunk.ends_with('\n');
        if let Some(labeled) = &mut self.labeled {
            labeled.push(stream == ShellStream::Stderr, chunk);
        }
        self.progress.chunk(chunk)
    }

    /// Publish the terminal and optional agent result with the same process
    /// facts.
    pub(super) fn finish(
        self,
        cmd: UiShellCommand,
        note: Option<String>,
        facts: tau_proto::ShellProcessFacts,
        tx: &Output,
    ) {
        let (ui, agent) = self.render(note);
        let cancelled = matches!(
            facts.reason(),
            tau_proto::ShellTerminationReason::Canceled
                | tau_proto::ShellTerminationReason::Timeout
        );
        super::publish_user_shell_finished(
            cmd,
            ui,
            agent.map(|a| a.shell_process_facts(facts)),
            facts.exit_code(),
            cancelled,
            tx,
        );
    }

    /// Build both bounded presentations, sharing one raw recovery artifact if
    /// needed.
    pub(super) fn render(mut self, note: Option<String>) -> (String, Option<ToolOutput>) {
        for (i, stream) in [ShellStream::Stdout, ShellStream::Stderr]
            .into_iter()
            .enumerate()
        {
            if !self.carry[i].is_empty() {
                self.observe(stream, "�");
            }
        }
        let lines = self
            .newlines
            .saturating_add(usize::from(self.bytes > 0 && !self.ends_with_lf));
        let ui_clipped = self
            .bytes
            .saturating_add(note.as_ref().map_or(0, |n| n.len() + 1))
            > MAX_OUTPUT_BYTES
            || MAX_OUTPUT_LINES < lines;
        let agent = self.labeled.take().map(|mut labeled| {
            labeled.finish_lines();
            let (text, omitted) = labeled.take(tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES);
            let output = ToolOutput::new().body(text.strip_prefix('\n').unwrap_or(&text));
            (output, omitted)
        });
        let agent_omitted = agent.as_ref().map_or(0, |(_, omitted)| *omitted);
        // Both audiences recover the same unlabelled, observed-order artifact.
        let retention = (ui_clipped || agent_omitted != 0).then(|| {
            crate::shell_output_spool::retention(
                &self.raw,
                self.bytes > self.raw.len(),
                Some(OutputOmission {
                    rendered_bytes_omitted: None,
                }),
            )
        });
        let ui = self.render_ui(
            lines,
            note.as_deref(),
            retention.as_ref().filter(|_| ui_clipped),
        );
        let agent = agent.map(|(output, omitted)| {
            let output = if let Some(note) = note {
                output.custom_header("detail", note)
            } else {
                output
            };
            if omitted != 0 {
                let mut retention = retention.expect("omitted output has retention");
                retention.omission = Some(OutputOmission {
                    rendered_bytes_omitted: Some(tau_proto::ByteCount::new(omitted)),
                });
                output
                    .custom_header("saved_output_format", "plain output in read order")
                    .output_retention(retention)
            } else {
                output
            }
        });
        (ui, agent)
    }
    /// Reserve room for truncation and lifecycle diagnostics before clipping
    /// shell text.
    fn render_ui(
        &self,
        lines: usize,
        note: Option<&str>,
        retention: Option<&tau_proto::OutputRetention>,
    ) -> String {
        let mut ui = self.raw[..self
            .raw
            .floor_char_boundary(self.raw.len().min(MAX_OUTPUT_BYTES))]
            .to_owned();
        if let Some(retention) = retention {
            let available = MAX_OUTPUT_BYTES.saturating_sub(note.map_or(0, |n| 1 + n.len()));
            let footer = recovery_footer(lines, self.bytes, retention.clone(), available);
            let budget = available.saturating_sub(footer.len());
            ui.truncate(ui.floor_char_boundary(budget));
            if let Some((end, _)) = ui.match_indices('\n').nth(MAX_OUTPUT_LINES - 1) {
                ui.truncate(end);
            }
            ui.push_str(&footer);
        }
        if let Some(note) = note {
            if !ui.is_empty() && !ui.ends_with('\n') {
                ui.push('\n');
            }
            ui.push_str(note);
        }
        ui
    }
}

/// Reserve metadata space after provider escaping: even a legal temporary
/// directory name may expand past the entire visible budget.
pub(super) fn recovery_footer(
    lines: usize,
    bytes: usize,
    mut retention: tau_proto::OutputRetention,
    budget: usize,
) -> String {
    let render = |retention| {
        let metadata = ToolOutput::new()
            .custom_header("total_lines", lines.to_string())
            .custom_header("total_bytes", bytes.to_string())
            .custom_header("truncation_warning", "Prefer narrower commands or filters.")
            .output_retention(retention)
            .into_response()
            .expect("valid capture metadata")
            .render();
        format!(
            "\n{}\n\n[tau-output-metadata]\n{metadata}",
            super::USER_OUTPUT_TRUNCATED_MARKER
        )
    };
    let footer = render(retention.clone());
    if footer.len() <= budget {
        return footer;
    }
    retention.saved = Some(tau_proto::SavedArtifact::Unavailable);
    render(retention)
}

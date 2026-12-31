//! Two bounded presentations of the same operator-command reads.

use tau_proto::{OutputOmission, ShellStream, ToolOutput, UiShellCommand};

use super::{
    CapturedOutput, CommandDetails, MAX_OUTPUT_BYTES, MAX_OUTPUT_LINES, MAX_SAVED_OUTPUT_BYTES,
    OutputStream, UserProgressBudget, command_details_output,
};
use crate::Output;
use crate::user_shell_output::bounded_operator_body;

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
    /// Formatted tail, only for commands addressed to an agent.
    formatted: Option<CapturedOutput>,
}

impl UserCapture {
    /// Start capturing shell output for the selected audience.
    pub(super) fn new(include_in_context: bool) -> Self {
        Self {
            formatted: include_in_context.then(CapturedOutput::default),
            ..Self::default()
        }
    }

    /// Decode each pipe separately; present complete characters in observation
    /// order.
    pub(super) fn observe_bytes(&mut self, stream: ShellStream, bytes: &[u8]) -> Option<String> {
        if let Some(capture) = &mut self.formatted {
            capture.push_bytes(
                match stream {
                    ShellStream::Stdout => OutputStream::Stdout,
                    ShellStream::Stderr => OutputStream::Stderr,
                },
                bytes,
            );
        }
        let index = usize::from(stream == ShellStream::Stderr);
        let text = super::output_stream::decode_chunk(&mut self.carry[index], bytes);
        self.observe_ui(&text)
    }

    /// Feed the UI, optional agent capture, and bounded live progress from one
    /// observation.
    fn observe_ui(&mut self, chunk: &str) -> Option<String> {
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
        let publisher = tx
            .user_shell
            .as_ref()
            .map_or("", |scope| scope.target.instance.as_str());
        let (ui, agent) = self.render(note, &cmd.command, facts, publisher);
        let cancelled = matches!(
            facts.reason(),
            tau_proto::ShellTerminationReason::Canceled
                | tau_proto::ShellTerminationReason::Timeout
        );
        super::publish_user_shell_finished(cmd, ui, agent, facts.exit_code(), cancelled, tx);
    }

    /// Render the plain UI view and the independently bounded native model
    /// view.
    pub(super) fn render(
        mut self,
        note: Option<String>,
        command: &str,
        facts: tau_proto::ShellProcessFacts,
        publisher: &str,
    ) -> (String, Option<ToolOutput>) {
        for i in 0..self.carry.len() {
            if !self.carry[i].is_empty() {
                self.observe_ui("�");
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
        let retention = ui_clipped.then(|| {
            crate::shell_output_spool::retention(
                &self.raw,
                self.bytes > self.raw.len(),
                Some(OutputOmission {
                    rendered_bytes_omitted: None,
                }),
            )
        });
        let ui = self.render_ui(lines, note.as_deref(), retention.as_ref());
        let agent = self.formatted.take().map(|mut capture| {
            capture.finish();
            let native = capture.truncate();
            let mut output = command_details_output(CommandDetails {
                status: facts.exit_code(),
                signal: facts.signal(),
                duration_seconds: None,
                termination_reason: facts.reason(),
                total_lines: native.was_truncated.then_some(native.total_lines),
                total_bytes: native.was_truncated.then_some(native.total_bytes),
                output: native.content,
                truncated: native.was_truncated,
                valid_utf8: !capture.stdout.had_invalid_utf8 && !capture.stderr.had_invalid_utf8,
                saved_output: None,
            });
            if let Some(note) = note {
                output =
                    output.custom_header("detail", crate::user_shell_output::header_preview(&note));
            }
            if native.was_truncated
                || bounded_operator_body(output.clone(), command, publisher).1 != 0
            {
                output = output.output_retention(crate::shell_output_spool::retention(
                    &capture.saved_output,
                    capture.saved_output_incomplete,
                    native.was_truncated.then_some(OutputOmission {
                        rendered_bytes_omitted: None,
                    }),
                ));
            }
            output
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

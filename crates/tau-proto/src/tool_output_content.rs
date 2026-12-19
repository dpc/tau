use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    CborValue, OutputRetention, SavedArtifact, ShellProcessFacts, ToolResponse, ToolResponseHeader,
};

/// Combined decoded UTF-8 budget for an exec child's machine result.
pub const MAX_EXEC_CAPTURE_BYTES: usize = 1024 * 1024;

/// One shared prefix in decoder emission order, split by source pipe.
/// The separate ordered rendering may have its own omissions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShellCapture {
    /// Decoded stdout with original line endings.
    pub stdout: String,
    /// Decoded stderr with original line endings.
    pub stderr: String,
    /// Whether either pipe emitted text beyond the shared budget.
    pub truncated: bool,
    /// Whether both complete streams were valid UTF-8, including omitted bytes.
    pub valid_utf8: bool,
}

/// Explicit producer presentation, separate from terminal outcome and image
/// content.
///
/// Always supply both terminal views. A complete body doubles as the
/// machine text unless `data` supplies a structured value. For process
/// records, the machine view shares the headers and facts and uses the
/// complete bounded capture in place of any differential body.
///
/// Machine data and semantic process/retention blocks never become implicit
/// body text. Use `into_cbor` at existing terminal carriers; `ToolResponse`
/// owns all model-visible escaping and framing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    /// Ordered explicit metadata, before generated semantic headers.
    headers: Vec<ToolResponseHeader>,
    /// Replacement model-visible body.
    body: String,
    /// Complete bounded text when the presentation body is only a tail.
    aggregate_body: Option<String>,
    /// Optional split streams accompanying the ordered shell preview.
    shell_capture: Option<ShellCapture>,
    /// Independent tool-specific data, never implicitly rendered.
    data: Option<CborValue>,
    /// Process observations, without terminal source authority.
    process: Option<ShellProcessFacts>,
    /// Rendering omission and local retention facts.
    retention: Option<OutputRetention>,
    /// Custom names checked at the final construction boundary.
    custom_names: Vec<String>,
}

/// Explicit wire discriminator, not an inferred tool-specific map shape.
pub(crate) const TOOL_OUTPUT_KIND: &str = "tool_output";

/// Recognize the explicit grammar, never arbitrary presentation-like field
/// names.
pub(crate) fn is_explicit_output(entries: &[(CborValue, CborValue)]) -> bool {
    entries.iter().any(|(key, value)| {
        matches!(key, CborValue::Text(key) if key == "kind")
            && matches!(value, CborValue::Text(value) if value == TOOL_OUTPUT_KIND)
    })
}

/// Select a terminal report for the existing publication or recording lanes.
/// Single-shot values already carry both views in their ordinary payload.
#[derive(Clone, Copy, Debug)]
pub enum ToolReportView {
    /// Direct consumers retain only the last unreported source.
    Differential,
    /// Nested consumers also need a self-contained machine value.
    Aggregate,
}

impl ToolReportView {
    /// Choose the historical report shape for a cassette or older harness.
    pub fn for_legacy_call(invoke: &crate::ToolStarted) -> Self {
        if invoke.parent_call_id.is_some() {
            Self::Aggregate
        } else {
            Self::Differential
        }
    }

    /// Check report-only fields before interception without choosing a view.
    pub fn validate_report_capture(event: &crate::Event) -> Result<(), &'static str> {
        let value = match event {
            crate::Event::ToolResultReported(result) => &result.result,
            crate::Event::ToolErrorReported(error) => {
                let Some(details) = &error.details else {
                    return Ok(());
                };
                details
            }
            _ => return Ok(()),
        };
        Self::decode_capture(value).map(|_| ())
    }

    /// Decode only reports that need lowering, rejecting explicit null
    /// captures.
    fn decode_capture(value: &CborValue) -> Result<Option<(ToolOutput, String)>, &'static str> {
        if !ToolOutput::has_report_capture(value) {
            return Ok(None);
        }
        let mut output = ToolOutput::from_cbor(value)?;
        if crate::cbor_field(value, "shell_capture").is_some() && output.shell_capture.is_none() {
            return Err("missing shell capture");
        }
        let capture = output
            .aggregate_body
            .take()
            .ok_or("missing tool output aggregate")?;
        Ok(Some((output, capture)))
    }

    /// Select the successful result or available error details, leaving
    /// cancellation and all harness-owned fields unchanged.
    pub fn select_event(self, event: &mut crate::Event) -> Result<(), &'static str> {
        match event {
            crate::Event::ToolResultReported(result) => self.select(&mut result.result),
            crate::Event::ToolErrorReported(error) => error
                .details
                .as_mut()
                .map_or(Ok(()), |details| self.select(details)),
            _ => Ok(()),
        }
    }

    /// Lower a dual report to the selected payload in place.
    /// This consumes report-only fields before ordinary observation; the
    /// selected payload remains subject to normal validation and rendering.
    pub fn select(self, value: &mut CborValue) -> Result<(), &'static str> {
        let Some((mut output, capture)) = Self::decode_capture(value)? else {
            return Ok(());
        };
        let streams = output.shell_capture.take();
        if matches!(self, Self::Aggregate) {
            output.data = Some(if output.process.is_some() {
                let mut fields = vec![("captured_output".into(), capture.into())];
                if let Some(streams) = streams {
                    fields.push((
                        "shell_capture".into(),
                        CborValue::serialized(&streams)
                            .map_err(|_| "shell capture serialization failed")?,
                    ));
                }
                CborValue::Map(fields)
            } else {
                capture.into()
            });
        }
        *value = output.into_cbor()?;
        Ok(())
    }
}

impl ToolOutput {
    /// Recognize the transient dual-view grammar without decoding the bodies.
    pub fn has_report_capture(value: &CborValue) -> bool {
        matches!(value, CborValue::Map(fields) if is_explicit_output(fields)
            && (crate::cbor_field(value, "aggregate_body").is_some()
                || crate::cbor_field(value, "shell_capture").is_some()))
    }

    /// Start empty; an empty output renders no text.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the model-visible body without interpreting its contents.
    #[must_use]
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self.aggregate_body = None;
        self.shell_capture = None;
        self
    }

    /// Retain the current body as a self-contained bounded capture and
    /// present only the final unreported text. Omit for single-shot text.
    #[must_use]
    pub fn stream_tail(mut self, tail: impl Into<String>) -> Self {
        self.aggregate_body
            .get_or_insert_with(|| std::mem::take(&mut self.body));
        self.body = tail.into();
        self
    }

    /// Attach decoded exec streams to a process report. Call after
    /// `.body(ordered_preview).stream_tail(unreported_text)`, even if the
    /// two strings are identical. Direct selection discards both captures.
    #[must_use]
    pub fn shell_capture(mut self, streams: ShellCapture) -> Self {
        self.shell_capture = Some(streams);
        self
    }

    /// Return the complete text, independent of update delivery.
    #[must_use]
    pub fn aggregate_text(&self) -> &str {
        self.aggregate_body.as_deref().unwrap_or(&self.body)
    }

    /// Replace independent machine data without affecting presentation or
    /// facts.
    #[must_use]
    pub fn data(mut self, data: CborValue) -> Self {
        self.data = Some(data);
        self
    }

    /// Describe the body layout using the standard format header.
    #[must_use]
    pub fn format(self, value: impl Into<String>) -> Self {
        self.set_header("format", value.into())
    }

    /// Record elapsed time using exact milliseconds (or finer nanoseconds).
    #[must_use]
    pub fn duration(self, value: Duration) -> Self {
        let text = if value.subsec_nanos().is_multiple_of(1_000_000) {
            format!("{}ms", value.as_millis())
        } else {
            format!("{}ns", value.as_nanos())
        };
        self.set_header("duration", text)
    }

    /// Attach a short diagnostic identifier, without changing terminal outcome.
    #[must_use]
    pub fn error(self, value: impl Into<String>) -> Self {
        self.set_header("error", value.into())
    }

    /// Describe an application status, without assigning terminal authority.
    #[must_use]
    pub fn status(self, value: impl Into<String>) -> Self {
        self.set_header("status", value.into())
    }

    /// Add extension-specific metadata; standard names are rejected on
    /// validation.
    ///
    /// Replacing a name retains its original position. No prefix is required.
    #[must_use]
    pub fn custom_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        if !self.custom_names.contains(&name) {
            self.custom_names.push(name.clone());
        }
        self.set_header(&name, value.into())
    }

    /// Replace process facts; canonical serialization generates their headers
    /// once.
    #[must_use]
    pub fn shell_process_facts(mut self, facts: ShellProcessFacts) -> Self {
        self.process = Some(facts);
        self
    }

    /// Replace retention facts without saving files or changing machine data.
    #[must_use]
    pub fn output_retention(mut self, retention: OutputRetention) -> Self {
        self.retention = Some(retention);
        self
    }

    /// Return independent tool-specific machine data.
    #[must_use]
    pub fn machine_data(&self) -> Option<&CborValue> {
        self.data.as_ref()
    }

    /// Return body text without rendering or sanitizing it.
    #[must_use]
    pub fn body_text(&self) -> &str {
        &self.body
    }

    /// Return ordered presentation metadata, including the semantic projection.
    #[must_use]
    pub fn headers(&self) -> Vec<ToolResponseHeader> {
        self.projected_headers()
    }

    /// Return producer process observations without assigning their source.
    #[must_use]
    pub const fn process_facts(&self) -> Option<ShellProcessFacts> {
        self.process
    }

    /// Return the identified rendering's omission and saved-output facts.
    #[must_use]
    pub const fn retention(&self) -> Option<&OutputRetention> {
        self.retention.as_ref()
    }

    /// Validate custom names and local-path representation before publication.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.aggregate_body.is_some() && self.data.is_some() {
            return Err("tool output has two aggregate values");
        }
        if let Some(streams) = &self.shell_capture {
            if self.aggregate_body.is_none() || self.process.is_none() {
                return Err("shell capture requires an ordered preview and process facts");
            }
            if streams.stdout.len() + streams.stderr.len() > MAX_EXEC_CAPTURE_BYTES {
                return Err("shell capture exceeds exec budget");
            }
        }
        if self.custom_names.iter().any(|name| reserved_header(name)) {
            return Err("custom header conflicts with a standard tool output header");
        }
        if let Some(OutputRetention {
            saved: Some(SavedArtifact::Available(saved)),
            ..
        }) = &self.retention
            && saved.path.to_str().is_none()
        {
            return Err("saved output path must be UTF-8");
        }
        Ok(())
    }

    /// Encode explicit presentation and independent facts in existing CBOR
    /// carriers.
    pub fn into_cbor(self) -> Result<CborValue, &'static str> {
        self.validate()?;
        let wire = OutputWire {
            kind: TOOL_OUTPUT_KIND.to_owned(),
            headers: self.projected_headers(),
            body: self.body,
            aggregate_body: self.aggregate_body,
            shell_capture: self.shell_capture,
            data: self.data,
            shell_process_facts: self.process,
            output_retention: self.retention,
        };
        CborValue::serialized(&wire).map_err(|_| "tool output serialization failed")
    }

    /// Read an explicit record, without guessing arbitrary result-map fields.
    pub fn from_cbor(value: &CborValue) -> Result<Self, &'static str> {
        if !matches!(value, CborValue::Map(entries) if is_explicit_output(entries)) {
            return Err("not an explicit tool output");
        }
        let wire: OutputWire = value
            .deserialized()
            .map_err(|_| "invalid explicit tool output")?;
        if wire.kind != TOOL_OUTPUT_KIND {
            return Err("not an explicit tool output");
        }
        let mut output = Self {
            body: wire.body,
            aggregate_body: wire.aggregate_body,
            shell_capture: wire.shell_capture,
            data: wire.data,
            process: wire.shell_process_facts,
            retention: wire.output_retention,
            ..Self::default()
        };
        let generated = output.projected_headers();
        for header in &generated {
            if wire
                .headers
                .iter()
                .filter(|item| item.key == header.key)
                .count()
                != 1
                || !wire.headers.contains(header)
            {
                return Err("tool output headers disagree with semantic facts");
            }
        }
        for header in wire.headers {
            if generated.iter().any(|item| item.key == header.key) {
                continue;
            }
            if semantic_header(&header.key) {
                return Err("tool output header has no corresponding semantic facts");
            }
            if output.headers.iter().any(|item| item.key == header.key) {
                return Err("duplicate tool output header");
            }
            output.headers.push(header);
        }
        output.validate()?;
        Ok(output)
    }

    /// Normalize through the shared response renderer while retaining the full
    /// record.
    pub fn into_response(self) -> Result<ToolResponse, &'static str> {
        let raw = self.into_cbor()?;
        Ok(ToolResponse::from_cbor(&raw))
    }

    fn set_header(mut self, name: &str, value: String) -> Self {
        if let Some(header) = self.headers.iter_mut().find(|header| header.key == name) {
            header.value = value;
        } else {
            self.headers.push(ToolResponseHeader {
                key: name.to_owned(),
                value,
            });
        }
        self
    }

    fn projected_headers(&self) -> Vec<ToolResponseHeader> {
        let mut headers = self.headers.clone();
        let mut push = |key: &str, value: String| {
            headers.push(ToolResponseHeader {
                key: key.to_owned(),
                value,
            });
        };
        if let Some(facts) = self.process {
            push("termination_reason", facts.reason().as_str().to_owned());
            if let Some(code) = facts.exit_code() {
                push("exit_code", code.to_string());
            }
            if let Some(signal) = facts.signal() {
                push("signal", signal.to_string());
            }
        }
        if let Some(retention) = &self.retention {
            if let Some(omission) = retention.omission {
                push("truncated", "true".to_owned());
                if let Some(bytes) = omission.rendered_bytes_omitted {
                    push("rendered_bytes_omitted", bytes.get().to_string());
                }
            }
            match &retention.saved {
                Some(SavedArtifact::Available(saved)) => {
                    push(
                        if saved.complete_rendering {
                            "full_output_path"
                        } else {
                            "saved_output_path"
                        },
                        saved.path.to_string_lossy().into_owned(),
                    );
                    if !saved.complete_rendering {
                        push("saved_output_truncated", "true".to_owned());
                        push(
                            "saved_output_bytes",
                            saved.retained_rendered_bytes.get().to_string(),
                        );
                    }
                }
                Some(SavedArtifact::Unavailable) => {
                    push("saved_output_unavailable", "true".to_owned())
                }
                None => {}
            }
        }
        headers
    }
}

fn reserved_header(name: &str) -> bool {
    matches!(name, "format" | "duration" | "error" | "status") || semantic_header(name)
}

fn semantic_header(name: &str) -> bool {
    matches!(
        name,
        "termination_reason"
            | "exit_code"
            | "signal"
            | "timed_out"
            | "truncated"
            | "rendered_bytes_omitted"
            | "full_output_path"
            | "saved_output_path"
            | "saved_output_truncated"
            | "saved_output_bytes"
            | "saved_output_unavailable"
    )
}

/// Serialized record with projected headers and separately preserved semantic
/// facts.
#[derive(Serialize, Deserialize)]
struct OutputWire {
    /// Explicit grammar discriminator.
    kind: String,
    /// Ordered model-visible header projection.
    headers: Vec<ToolResponseHeader>,
    /// Model-visible body.
    body: String,
    /// Protocol 29.44 report-only text, absent when the body is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aggregate_body: Option<String>,
    /// Protocol 29.45 report-only split capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell_capture: Option<ShellCapture>,
    /// Independent tool-specific payload.
    data: Option<CborValue>,
    /// Producer process observations.
    shell_process_facts: Option<ShellProcessFacts>,
    /// Rendering omission and retention facts.
    output_retention: Option<OutputRetention>,
}

#[cfg(test)]
mod tests;

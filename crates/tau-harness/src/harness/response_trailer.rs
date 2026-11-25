//! Controls authored on the last standalone line of a final assistant message.

#[cfg(test)]
mod tests;

use super::*;

/// A validated control retained with its owning terminal publication.
#[derive(Clone, Debug)]
pub(crate) enum ResponseTrailer {
    /// The same model-authored report accepted by the foreground status tool.
    Status(crate::WorkStatusReport),
}

impl ResponseTrailer {
    /// Parse a registered directive. Unknown or malformed lines remain prose.
    fn parse(line: &str) -> Option<Self> {
        if let Some(value) = line.strip_prefix(tau_proto::response_trailer::STATUS_PREFIX) {
            let (phase, title) = value.split_once(" - ")?;
            use tau_proto::AgentWorkStatusPhase as Phase;
            let phase = match phase {
                "working" => Phase::Working,
                "waiting" => Phase::Waiting,
                "blocked" => Phase::Blocked,
                "done" => Phase::Done,
                _ => return None,
            };
            crate::WorkStatusReport::new(phase, title.to_owned())
                .ok()
                .map(Self::Status)
        } else {
            None
        }
    }

    /// Check this control's capability on the originating prompt and live
    /// route.
    fn authorized(&self, harness: &Harness, cid: &AgentId, prompt: &AgentPromptId) -> bool {
        let name = match self {
            Self::Status(_) => "status",
        };
        harness
            .resolve_enabled_tool_spec_for_prompt(&ToolName::new(name), prompt)
            .is_some_and(|spec| {
                spec.name.as_str() == name
                    && harness.tool_identity_is_authorized(&spec.name, Some(cid))
                    && harness
                        .tool_routing
                        .registry
                        .resolve_provider(name)
                        .is_some_and(|owner| owner.kind == tau_core::ToolProviderKind::Internal)
            })
    }

    /// Project the report for final-status and compaction policy before commit.
    pub(super) fn report(&self) -> &crate::WorkStatusReport {
        match self {
            Self::Status(report) => report,
        }
    }

    /// Apply a committed control through its normal live transition owner.
    pub(super) fn apply(self, harness: &mut Harness, cid: &AgentId) {
        match self {
            Self::Status(report) => {
                if let Err(error) = harness.report_agent_work_status(cid, report) {
                    harness.emit_harness_failure(&error);
                }
            }
        }
    }
}

/// Separate a registered last line from the prose, outside Markdown fences.
fn split_trailer(text: &str, eligible_start: usize) -> Option<(&str, ResponseTrailer)> {
    let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
    let (before, line) = trimmed.rsplit_once('\n').unwrap_or(("", trimmed));
    if trimmed.len() - line.len() < eligible_start {
        return None;
    }
    let trailer = ResponseTrailer::parse(line)?;
    let mut fence = None;
    for line in before.lines() {
        let unindented = line.trim_start_matches(' ');
        if line.len() - unindented.len() > 3 {
            continue;
        }
        let Some(marker @ (b'`' | b'~')) = unindented.bytes().next() else {
            continue;
        };
        let width = unindented.bytes().take_while(|&b| b == marker).count();
        if width < 3 {
            continue;
        }
        let suffix = &unindented[width..];
        match fence {
            Some((kind, count)) if kind == marker && count <= width && suffix.trim().is_empty() => {
                fence = None
            }
            None if marker == b'~' || !suffix.contains('`') => fence = Some((marker, width)),
            _ => {}
        }
    }
    let before = before.strip_suffix('\r').unwrap_or(before);
    fence
        .is_none()
        .then_some((if before.trim().is_empty() { "" } else { before }, trailer))
}

impl Harness {
    /// Remove an authorized final control from typed assistant prose. Never
    /// parse a tool result, raw sidecar, intermediate phase, or reasoning item.
    pub(super) fn take_response_trailer(
        &self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        projection: &mut terminal_response_projection::TerminalResponseProjection,
    ) -> Option<ResponseTrailer> {
        if response.stop_reason != ProviderStopReason::EndTurn
            || response.error.is_some()
            || response.failure_kind.is_some()
            || !projection.tool_calls.is_empty()
            || projection.contains_compaction
        {
            return None;
        }
        let (last, earlier) = response.output_items.split_last_mut()?;
        let ContextItem::Message(message) = last else {
            return None;
        };
        if message.role != ContextRole::Assistant
            || !matches!(
                message.phase,
                None | Some(tau_proto::MessagePhase::FinalAnswer)
            )
        {
            return None;
        }
        let aggregate = projection.assistant_text.as_mut()?;
        let len = message.content.iter().try_fold(0, |len, part| match part {
            ContentPart::Text { text } => Some(len + text.len()),
            ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => Some(len),
            _ => None,
        })?;
        let start = aggregate.len().checked_sub(len)?;
        let (body, trailer) = split_trailer(aggregate, start)?;
        if !trailer.authorized(self, cid, &response.agent_prompt_id) {
            return None;
        }
        // Watcher summaries omit PartialAnswer items. A directive must also
        // be a standalone line outside fences in that narrower projection.
        if earlier.iter().any(|item| matches!(item, ContextItem::Message(msg) if msg.phase == Some(tau_proto::MessagePhase::PartialAnswer))) {
            let mut summary = assistant_text_from_output_items(earlier).unwrap_or_default();
            let eligible = summary.len();
            summary.push_str(&aggregate[start..]);
            split_trailer(&summary, eligible)?;
        }
        let mut keep = body.len().saturating_sub(start);
        aggregate.truncate(start + keep);
        if aggregate.is_empty() {
            projection.assistant_text = None;
        }
        for part in &mut message.content {
            if let ContentPart::Text { text } = part {
                text.truncate(keep.min(text.len()));
                keep -= text.len();
            }
        }
        // Keep even an empty typed assistant message. It is the authoritative
        // replacement for streamed prose, including for one-shot clients.
        Some(trailer)
    }
}

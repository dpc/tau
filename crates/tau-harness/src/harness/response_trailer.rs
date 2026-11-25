//! Controls authored on the last standalone line of a completed assistant
//! message.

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
    /// Recognize only completed assistant messages. Tool and reasoning items
    /// neither contribute prose nor disqualify a neighboring message.
    pub(super) fn take_response_trailers(
        &self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        projection: &mut terminal_response_projection::TerminalResponseProjection,
    ) -> Vec<ResponseTrailer> {
        let Some(aggregate) = projection.assistant_text.as_deref() else {
            return Vec::new();
        };
        if projection.contains_compaction
            || !aggregate.contains(tau_proto::response_trailer::STATUS_PREFIX)
        {
            return Vec::new();
        }
        let mut end = 0;
        let mut cuts = Vec::new();
        let mut saw_partial = false;
        let mut has_prose = false;
        let mut previous_cut_end = 0;
        for (index, item) in response.output_items.iter().enumerate() {
            let ContextItem::Message(message) = item else {
                continue;
            };
            if message.role != ContextRole::Assistant {
                continue;
            }
            let start = end;
            let mut plain = true;
            for part in &message.content {
                match part {
                    ContentPart::Text { text } => end += text.len(),
                    ContentPart::HarnessInternalText { text, .. }
                    | ContentPart::SyntheticCompactionSummary { text } => {
                        plain = false;
                        end += text.len();
                    }
                    ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => {}
                }
            }
            let check_summary = saw_partial;
            saw_partial |= message.phase == Some(tau_proto::MessagePhase::PartialAnswer);
            if !plain || !aggregate[start..end].contains(tau_proto::response_trailer::STATUS_PREFIX)
            {
                continue;
            }
            let Some((body, trailer)) = split_trailer(&aggregate[..end], start) else {
                continue;
            };
            if !trailer.authorized(self, cid, &response.agent_prompt_id) {
                continue;
            }
            // Partial answers are omitted in watcher summaries. Preserve the
            // line and fence boundaries of that view as well as the full text.
            if check_summary && message.phase != Some(tau_proto::MessagePhase::PartialAnswer) {
                let mut summary = assistant_text_from_output_items(&response.output_items[..index])
                    .unwrap_or_default();
                let eligible = summary.len();
                summary.push_str(&aggregate[start..end]);
                if split_trailer(&summary, eligible).is_none() {
                    continue;
                }
            }
            // A later message will join this prose directly. Retain the
            // preceding line ending so removing the directive cannot merge
            // paragraphs or attach the next message to a closing fence.
            let body_end = body.len().max(start);
            has_prose |= !aggregate[previous_cut_end..body_end].trim().is_empty();
            previous_cut_end = end;
            let keep = if has_prose && end < aggregate.len() {
                let trimmed = aggregate[start..end].trim_end_matches([' ', '\t', '\r', '\n']);
                start + trimmed.rfind('\n').map_or(0, |pos| pos + 1)
            } else {
                body_end
            };
            cuts.push((index, start, keep..end, trailer));
        }
        if cuts.is_empty() {
            return Vec::new();
        }
        let mut prose = String::new();
        let mut copied = 0;
        let mut trailers = Vec::with_capacity(cuts.len());
        for (index, start, cut, trailer) in cuts {
            prose.push_str(&aggregate[copied..cut.start]);
            copied = cut.end;
            let ContextItem::Message(message) = &mut response.output_items[index] else {
                unreachable!()
            };
            let mut keep = cut.start - start;
            for part in &mut message.content {
                if let ContentPart::Text { text } = part {
                    text.truncate(keep.min(text.len()));
                    keep -= text.len();
                }
            }
            trailers.push(trailer);
        }
        prose.push_str(&aggregate[copied..]);
        projection.assistant_text = (!prose.is_empty()).then_some(prose);
        trailers
    }
}

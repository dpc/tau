//! Controls authored on the last standalone line of a completed assistant
//! message.

#[cfg(test)]
mod tests;

use super::*;

/// A validated control retained with its owning terminal publication.
#[derive(Clone, Debug)]
pub(crate) enum ResponseTrailer {
    /// A model-authored status report.
    Status(crate::WorkStatusReport),
    /// A short, validated request for human action.
    Attention(String),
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
        } else if let Some(reason) =
            line.strip_prefix(tau_proto::response_trailer::ATTENTION_PREFIX)
        {
            let reason = reason.trim();
            (!reason.is_empty()
                && reason.len() <= 256
                && !reason
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')))
            .then(|| Self::Attention(reason.to_owned()))
        } else {
            None
        }
    }

    /// Check this control's capability on the originating prompt and live
    /// route.
    fn authorized(&self, harness: &Harness, cid: &AgentId, prompt: &AgentPromptId) -> bool {
        let runtime = &harness.prompt_coordination.prompt_runtime;
        let (name, prompts) = match self {
            Self::Status(_) => ("status", &runtime.trailer_prompts.status),
            Self::Attention(_) => ("request_attention", &runtime.trailer_prompts.attention),
        };
        prompts.contains(prompt)
            && harness.tool_identity_is_authorized(&ToolName::new(name), Some(cid))
            && harness.has_internal_capability(name)
    }

    /// Project the report for final-status and compaction policy before commit.
    pub(super) fn report(&self) -> Option<&crate::WorkStatusReport> {
        match self {
            Self::Status(report) => Some(report),
            Self::Attention(_) => None,
        }
    }

    /// Apply a committed control through its normal live transition owner.
    pub(super) fn apply(self, harness: &mut Harness, cid: &AgentId) {
        match self {
            Self::Attention(reason) => {
                if let Some(id) = harness
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .and_then(|agent| agent.identity.agent_id.as_ref())
                {
                    harness.publish_event(
                        Some(harness_connection_id()),
                        Event::AgentAttentionRequested(tau_proto::AgentAttentionRequested {
                            session_id: harness.session_runtime.current_session_id.clone(),
                            agent_id: crate::parse_agent_id(id),
                            reason,
                        }),
                    );
                }
            }
            Self::Status(report) => {
                if let Err(error) = harness.report_agent_work_status(cid, report) {
                    harness.emit_harness_failure(&error);
                }
            }
        }
    }
}

/// Collect the contiguous trailer lines at the end of one eligible message.
fn trailer_lines(text: &str, eligible_start: usize) -> Vec<(usize, ResponseTrailer)> {
    let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
    let mut lines = Vec::new();
    let mut end = trimmed.len();
    for line in trimmed.rsplit('\n') {
        let start = end - line.len();
        if start < eligible_start {
            break;
        }
        let Some(trailer) = ResponseTrailer::parse(line.trim_end_matches([' ', '\t', '\r'])) else {
            break;
        };
        lines.push((start, trailer));
        end = start.saturating_sub(1);
    }
    if lines.is_empty() || inside_fence(&text[..end]) {
        return Vec::new();
    }
    lines.reverse();
    lines
}

/// Whether the prefix ends inside a Markdown code fence.
fn inside_fence(before: &str) -> bool {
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
    fence.is_some()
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
            || !tau_proto::response_trailer::contains_prefix(aggregate)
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
            if !plain || !tau_proto::response_trailer::contains_prefix(&aggregate[start..end]) {
                continue;
            }
            let lines = trailer_lines(&aggregate[..end], start);
            if lines.is_empty() {
                continue;
            }
            // Partial answers are omitted in watcher summaries. Preserve the
            // line and fence boundaries of that view as well as the full text.
            if check_summary && message.phase != Some(tau_proto::MessagePhase::PartialAnswer) {
                let mut summary = assistant_text_from_output_items(&response.output_items[..index])
                    .unwrap_or_default();
                let eligible = summary.len();
                summary.push_str(&aggregate[start..end]);
                if trailer_lines(&summary, eligible).len() != lines.len() {
                    continue;
                }
            }
            // A later message will join this prose directly. Retain the
            // preceding line ending so removing the directive cannot merge
            // paragraphs or attach the next message to a closing fence.
            let mut lines = lines.into_iter().peekable();
            while let Some((first, trailer)) = lines.next() {
                if !trailer.authorized(self, cid, &response.agent_prompt_id) {
                    continue;
                }
                let mut accepted = vec![trailer];
                while lines
                    .peek()
                    .is_some_and(|(_, t)| t.authorized(self, cid, &response.agent_prompt_id))
                {
                    accepted.push(lines.next().expect("peeked").1);
                }
                let cut_end = lines.peek().map_or(end, |(pos, _)| *pos);
                let prefix = &aggregate[previous_cut_end..first];
                has_prose |= !prefix.trim().is_empty();
                let keep = if !has_prose {
                    start
                } else if cut_end < aggregate.len() {
                    first
                } else {
                    let before = aggregate[..first]
                        .strip_suffix('\n')
                        .unwrap_or(&aggregate[..first]);
                    before.strip_suffix('\r').unwrap_or(before).len().max(start)
                };
                previous_cut_end = cut_end;
                cuts.push((index, start, keep..cut_end, accepted));
            }
        }
        if cuts.is_empty() {
            return Vec::new();
        }
        let mut prose = String::new();
        let mut copied = 0;
        let mut trailers = Vec::with_capacity(cuts.len());
        for (_, _, cut, accepted) in &cuts {
            prose.push_str(&aggregate[copied..cut.start]);
            copied = cut.end;
            trailers.extend(accepted.iter().cloned());
        }
        for (index, start, cut, _) in cuts.into_iter().rev() {
            let ContextItem::Message(message) = &mut response.output_items[index] else {
                unreachable!()
            };
            let mut offset = start;
            for part in &mut message.content {
                if let ContentPart::Text { text } = part {
                    let len = text.len();
                    let from = cut.start.saturating_sub(offset).min(len);
                    let to = cut.end.saturating_sub(offset).min(len);
                    text.replace_range(from..to, "");
                    offset += len;
                }
            }
        }
        prose.push_str(&aggregate[copied..]);
        projection.assistant_text = (!prose.is_empty()).then_some(prose);
        trailers
    }
}

//! Controls authored on the last standalone line of a completed assistant
//! message.

#[cfg(test)]
mod tests;

use tau_proto::ToolUseState;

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
    /// Validate the same status values for tool arguments and trailers.
    fn status(state: &str, description: String) -> Result<crate::WorkStatusReport, String> {
        use tau_proto::AgentWorkStatusPhase as Phase;
        let phase = match state {
            "working" => Phase::Working,
            "waiting" => Phase::Waiting,
            "blocked" => Phase::Blocked,
            "done" => Phase::Done,
            _ => return Err("status state must be working, waiting, blocked, or done".to_owned()),
        };
        crate::WorkStatusReport::new(phase, description)
    }

    /// Normalize a one-line reason for both authorized entry points.
    fn attention(reason: &str) -> Result<String, String> {
        let reason = reason.trim();
        if reason.is_empty()
            || reason.len() > 256
            || reason
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(
                "reason must be one line without control characters and 1–256 UTF-8 bytes"
                    .to_owned(),
            );
        }
        Ok(reason.to_owned())
    }

    /// Parse a registered directive. Unknown or malformed lines remain prose.
    fn parse(line: &str) -> Option<Self> {
        if let Some(value) = line.strip_prefix(tau_proto::response_trailer::STATUS_PREFIX) {
            let (state, description) = value.split_once(" - ")?;
            Self::status(state, description.to_owned())
                .ok()
                .map(Self::Status)
        } else if let Some(reason) =
            line.strip_prefix(tau_proto::response_trailer::ATTENTION_PREFIX)
        {
            Self::attention(reason).ok().map(Self::Attention)
        } else {
            None
        }
    }

    /// Check this control's capability on the originating prompt and live
    /// route.
    fn authorized(&self, harness: &Harness, cid: &AgentId, prompt: &AgentPromptId) -> bool {
        let runtime = &harness.prompt_coordination.prompt_runtime;
        let prompts = match self {
            Self::Status(_) => &runtime.trailer_prompts.status,
            Self::Attention(_) => &runtime.trailer_prompts.attention,
        };
        let name = self.tool_name();
        prompts.contains(prompt)
            && harness.tool_identity_is_authorized(&ToolName::new(name), Some(cid))
            && harness.has_internal_capability(name)
    }

    /// Registered internal capability backing this control.
    fn tool_name(&self) -> &'static str {
        match self {
            Self::Status(_) => "status",
            Self::Attention(_) => "request_attention",
        }
    }

    /// Whether this already-granted control also requires live main
    /// eligibility.
    pub(super) fn requires_main(&self, harness: &Harness) -> bool {
        harness
            .config
            .tool_policy
            .canonical_main_only
            .iter()
            .any(|name| name.as_str() == self.tool_name())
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
                harness.publish_agent_attention(cid, reason);
            }
            Self::Status(report) => {
                if let Err(error) = harness.report_agent_work_status(cid, report) {
                    harness.emit_harness_failure(&error);
                }
            }
        }
    }
}

impl Harness {
    /// Apply a status tool call through the same reducer as a committed
    /// trailer, returning display metadata only for an accepted report.
    pub(crate) fn apply_status_control(
        &mut self,
        cid: &AgentId,
        state: &str,
        description: String,
    ) -> Result<ToolUseState, String> {
        let report = ResponseTrailer::status(state, description)?;
        let display = accepted_control_display(state, report.title());
        self.report_agent_work_status(cid, report).map(|_| display)
    }

    /// Validate and publish attention from a tool call.
    pub(crate) fn apply_attention_control(
        &mut self,
        cid: &AgentId,
        reason: &str,
    ) -> Result<ToolUseState, String> {
        let reason = ResponseTrailer::attention(reason)?;
        let display = accepted_control_display("", &reason);
        self.publish_agent_attention(cid, reason)
            .then_some(display)
            .ok_or_else(|| "agent identity is unavailable".to_owned())
    }

    /// Emit the live attention event once per accepted control.
    fn publish_agent_attention(&mut self, cid: &AgentId, reason: String) -> bool {
        let Some(id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_ref())
        else {
            return false;
        };
        self.publish_event(
            Some(harness_connection_id()),
            Event::AgentAttentionRequested(tau_proto::AgentAttentionRequested {
                session_id: self.session_runtime.current_session_id.clone(),
                agent_id: crate::parse_agent_id(id),
                reason,
            }),
        );
        true
    }
}

/// Describe a successful synchronous control using its canonical one-line
/// label.
///
/// See the [tool status line
/// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
fn accepted_control_display(mode: &str, label: &str) -> ToolUseState {
    let args = if label.len() > 80 {
        format!("{}…", &label[..label.floor_char_boundary(80)])
    } else {
        label.to_owned()
    };
    ToolUseState {
        args,
        mode: mode.to_owned(),
        status_text: "ok".into(),
        ..Default::default()
    }
}

/// Collect the contiguous trailer lines at the end of one eligible message.
fn trailer_lines(text: &str, eligible_start: usize) -> Vec<(usize, ResponseTrailer)> {
    let trimmed = text[eligible_start..].trim_end_matches([' ', '\t', '\r', '\n']);
    let mut lines = Vec::new();
    let mut end = trimmed.len();
    for line in trimmed.rsplit('\n') {
        let start = end - line.len();
        let Some(trailer) = ResponseTrailer::parse(line.trim_end_matches([' ', '\t', '\r'])) else {
            break;
        };
        lines.push((eligible_start + start, trailer));
        end = start.saturating_sub(1);
    }
    // Each message starts a new directive line, but the rendered Markdown can
    // carry an open fence from a previous message.
    if lines.is_empty() || inside_fence(&text[..eligible_start + end]) {
        return Vec::new();
    }
    lines.reverse();
    lines
}

/// Whether the prefix ends inside a Markdown code fence.
fn inside_fence(before: &str) -> bool {
    let mut fence = None;
    advance_fence(&mut fence, before);
    fence.is_some()
}

/// Scan text starting at a logical line boundary, carrying any open fence.
fn advance_fence(fence: &mut Option<(u8, usize)>, text: &str) {
    for line in text.lines() {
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
        match *fence {
            Some((kind, count)) if kind == marker && count <= width && suffix.trim().is_empty() => {
                *fence = None
            }
            None if marker == b'~' || !suffix.contains('`') => *fence = Some((marker, width)),
            _ => {}
        }
    }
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
        let prompt = response.agent_prompt_id.clone();
        Self::project_response_trailers(response, projection, |trailer| {
            trailer.authorized(self, cid, &prompt)
        })
    }

    /// Reproject from the original typed text, removing only still-granted
    /// controls. Recalculate whitespace cuts as runs can split at a veto.
    pub(super) fn project_response_trailers(
        response: &mut ProviderResponseFinished,
        projection: &mut terminal_response_projection::TerminalResponseProjection,
        authorized: impl Fn(&ResponseTrailer) -> bool,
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
        let mut full_fence = None;
        let mut summary_fence = None;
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
            let partial = message.phase == Some(tau_proto::MessagePhase::PartialAnswer);
            saw_partial |= partial;
            // Directives cannot change the fence state, so the whole message
            // also gives the state at the start of any trailing block.
            advance_fence(&mut full_fence, &aggregate[start..end]);
            if !partial {
                advance_fence(&mut summary_fence, &aggregate[start..end]);
            }
            if full_fence.is_some() || (!partial && summary_fence.is_some()) {
                continue;
            }
            if !plain || !tau_proto::response_trailer::contains_prefix(&aggregate[start..end]) {
                continue;
            }
            let lines = trailer_lines(&aggregate[..end], start);
            if lines.is_empty() {
                continue;
            }
            // Partial answers are omitted in watcher summaries. Also check
            // whether the trailer is inside a fence in that view.
            if check_summary && !partial {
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
                if !authorized(&trailer) {
                    continue;
                }
                let mut accepted = vec![trailer];
                while lines.peek().is_some_and(|(_, t)| authorized(t)) {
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
            for (part_index, part) in message.content.iter_mut().enumerate() {
                if let ContentPart::Text { text } = part {
                    let len = text.len();
                    let from = cut.start.saturating_sub(offset).min(len);
                    let to = cut.end.saturating_sub(offset).min(len);
                    if from < to {
                        // SPEC-provider-history-continuity: presentation
                        // consumes controls; provider history retains the exact
                        // typed part.
                        response.accepted_trailer_text.push(
                            tau_proto::response_trailer::OmittedText {
                                item: index,
                                part: part_index,
                                offset: from,
                                text: text[from..to].to_owned(),
                            },
                        );
                        text.replace_range(from..to, "");
                    }
                    offset += len;
                }
            }
        }
        response
            .accepted_trailer_text
            .sort_unstable_by_key(|cut| (cut.item, cut.part, cut.offset));
        prose.push_str(&aggregate[copied..]);
        projection.assistant_text = (!prose.is_empty()).then_some(prose);
        trailers
    }
}

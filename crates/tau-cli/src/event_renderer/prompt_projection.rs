//! Bounded prompt, response, message-label, and timer projections.

use tau_themes::names;

use super::{EventRenderer, InternalPromptBlockEntry, InternalPromptProjection};
use crate::event_renderer::TIMER_WAKEUP_CTX_PREFIX;
use crate::markdown_render::markdown_block_with_osc8;

/// Extracts only parent-supplied task bytes, excluding authenticated bootstrap
/// spans. Invalid ranges fail closed rather than displaying injected
/// instructions.
pub(super) fn custom_task_text(text: &str, spans: &[tau_proto::TrustedInternalSpan]) -> String {
    let mut ranges = spans
        .iter()
        .map(|span| (span.start as usize, span.end as usize))
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    let mut custom = String::new();
    let mut cursor = 0;
    for (start, end) in ranges {
        if end < start || text.get(start..end).is_none() {
            return String::new();
        }
        if cursor < start {
            custom.push_str(&text[cursor..start]);
        }
        cursor = cursor.max(end);
    }
    custom.push_str(&text[cursor..]);
    custom
}

impl EventRenderer {
    /// Renders one canonical extension, delegated-task, or harness-internal
    /// prompt.
    pub(super) fn render_source_aware_prompt_block(
        &self,
        submission_source: &tau_proto::PromptSubmissionSource,
        text: &str,
    ) -> tau_cli_term::StyledBlock {
        match submission_source {
            tau_proto::PromptSubmissionSource::Extension { name, .. } => {
                let compact = format!(
                    "External `{}` message",
                    tau_proto::visible_escape_metadata(name.as_str())
                );
                self.external_message_block(&compact, &format!("{compact}:\n{text}"), None)
            }
            tau_proto::PromptSubmissionSource::DelegatedTask => self.external_message_block(
                "Starting prompt",
                &format!("Starting prompt:\n{text}"),
                None,
            ),
            tau_proto::PromptSubmissionSource::HarnessInternal
                if self.presentation.verbose_mode && self.presentation.show_internal_prompts =>
            {
                self.marked_plain_block(
                    tau_themes::names::SYSTEM_NOTIFICATION_PAYLOAD,
                    &self.resources.markers.notice,
                    text,
                )
            }
            tau_proto::PromptSubmissionSource::HarnessInternal
            | tau_proto::PromptSubmissionSource::HumanUi => Self::empty_block(),
        }
    }

    /// Renders a retained model-facing prompt under current UI settings.
    pub(super) fn render_internal_prompt_projection(
        &self,
        projection: &InternalPromptProjection,
    ) -> tau_cli_term::StyledBlock {
        let delegated = matches!(
            projection,
            InternalPromptProjection::SourceAware {
                submission_source: tau_proto::PromptSubmissionSource::DelegatedTask,
                ..
            }
        );
        if !delegated
            && !self.notice_visible(
                tau_proto::NoticePurpose::Diagnostic,
                tau_proto::NoticeLevel::Info,
            )
        {
            return Self::empty_block();
        }
        match projection {
            InternalPromptProjection::SourceAware {
                submission_source,
                text,
            } => self.render_source_aware_prompt_block(submission_source, text),
            InternalPromptProjection::ContextSizeAlert { text } => {
                self.context_size_alert_block(text)
            }
            InternalPromptProjection::TimerWakeup {
                timer_id,
                text,
                content,
            } => self.timer_wakeup_block(timer_id.as_deref(), text.as_deref(), content.as_ref()),
        }
    }

    /// Renders one typed context-size alert.
    pub(super) fn context_size_alert_block(&self, text: &str) -> tau_cli_term::StyledBlock {
        self.internal_notice_block(text)
    }

    /// Renders one typed timer wakeup from its semantic payload fields.
    pub(super) fn timer_wakeup_block(
        &self,
        timer_id: Option<&str>,
        text: Option<&str>,
        content: Option<&tau_proto::InternalPromptContent>,
    ) -> tau_cli_term::StyledBlock {
        self.internal_notice_block(match (timer_id, content) {
            (Some(timer_id), Some(content)) => timer_body_summary(timer_id, content.ui_body()),
            (Some(timer_id), None) => timer_wakeup_summary(timer_id, text),
            (None, content) => {
                let body = content
                    .map(|content| content.ui_body().as_str())
                    .or(text)
                    .unwrap_or_default();
                if body.is_empty() {
                    "Timer woke this agent".to_owned()
                } else {
                    format!("Timer woke this agent:\n{body}")
                }
            }
        })
    }

    /// Retain a timer projection for correlated harness prompts and extension
    /// prompts with timer activation provenance.
    pub(super) fn handle_timer_wakeup_prompt(
        &mut self,
        message_class: tau_proto::PromptMessageClass,
        submission_source: &tau_proto::PromptSubmissionSource,
        ctx_id: Option<&str>,
        text: Option<&str>,
        content: Option<&tau_proto::InternalPromptContent>,
    ) -> bool {
        if matches!(
            content,
            Some(tau_proto::InternalPromptContent::CapturedTurn(_))
        ) || !message_class.is_internal()
        {
            return false;
        }
        let timer_id = timer_wakeup_ctx(ctx_id).map(|(id, _)| id);
        match submission_source {
            tau_proto::PromptSubmissionSource::Extension {
                timer_fired: true, ..
            } => {}
            tau_proto::PromptSubmissionSource::HarnessInternal if timer_id.is_some() => {}
            _ => return false,
        }
        let projection = InternalPromptProjection::TimerWakeup {
            timer_id: timer_id.map(str::to_owned),
            text: text.map(str::to_owned),
            content: content.cloned(),
        };
        let block_id = self.resources.handle.print_output(
            "timer-wakeup",
            self.render_internal_prompt_projection(&projection),
        );
        self.transcript
            .history
            .internal_prompt_history
            .push(InternalPromptBlockEntry {
                block_id,
                projection,
            });
        true
    }
}

/// Renders settled thinking without leaving a marker when the text is hidden.
pub(super) fn render_thinking_block(
    theme: &tau_themes::Theme,
    prefix: &str,
    text: &str,
    osc8_links: bool,
) -> tau_cli_term::StyledBlock {
    crate::markdown_render::markdown_prefixed_block_with_osc8(
        theme,
        names::AGENT_THINKING,
        if text.is_empty() { "" } else { prefix },
        text,
        osc8_links,
    )
}

/// Maximum rendered terminal columns for a supplemental agent message name.
pub(super) const AGENT_MESSAGE_NAME_MAX_COLUMNS: usize = 48;
/// Maximum rendered UTF-8 bytes for a supplemental agent message name.
pub(super) const AGENT_MESSAGE_NAME_MAX_BYTES: usize = 192;
/// Maximum bytes inspected at either end of a queued prompt.
pub(super) const QUEUED_PROJECTION_WINDOW_BYTES: usize = 16 * 1024;

/// Builds the shared synthetic queued suffix without inheriting message styles.
pub(super) fn queued_marker(
    theme: &tau_themes::Theme,
    osc8_links: bool,
) -> tau_cli_term::StyledText {
    markdown_block_with_osc8(
        theme,
        tau_themes::names::QUEUED_INDICATOR,
        " (queued)",
        osc8_links,
    )
    .content
}

/// Inserts a synthetic queue suffix at the end of the first logical line.
pub(super) fn append_queued_marker(
    text: &mut tau_cli_term::StyledText,
    marker: tau_cli_term::StyledText,
) {
    let mut spans = Vec::new();
    let mut marker = Some(marker);
    for span in text.spans() {
        if marker.is_some()
            && let Some(newline) = span.text.find(['\r', '\n'])
        {
            let mut first = span.clone();
            first.text.truncate(newline);
            spans.push(first);
            spans.extend(
                marker
                    .take()
                    .expect("marker is present")
                    .spans()
                    .iter()
                    .cloned(),
            );
            let mut rest = span.clone();
            rest.text = rest.text[newline..].to_owned();
            spans.push(rest);
        } else {
            spans.push(span.clone());
        }
    }
    if let Some(marker) = marker {
        spans.extend(marker.spans().iter().cloned());
    }
    *text = spans.into();
}

/// Returns the bounded first logical line of queued prompt text.
pub(super) fn bounded_queued_line_start(text: &str) -> &str {
    let mut end = text.len().min(QUEUED_PROJECTION_WINDOW_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let window = &text[..end];
    window
        .find(['\n', '\r'])
        .map_or(window, |line_end| &window[..line_end])
}

/// Returns the bounded final logical line of queued prompt text.
pub(super) fn bounded_queued_line_end(text: &str) -> &str {
    let mut start = text.len().saturating_sub(QUEUED_PROJECTION_WINDOW_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let window = &text[start..];
    window
        .rfind(['\n', '\r'])
        .map_or(window, |line_end| &window[line_end + 1..])
}

/// Builds the bounded two-line queued-prompt terminal projection.
pub(super) fn queued_prompt_projection(
    theme: &tau_themes::Theme,
    osc8_links: bool,
    prefix: tau_cli_term::StyledText,
    text: &str,
) -> tau_cli_term::TwoLineElision {
    let styled_prompt = |value| {
        markdown_block_with_osc8(
            theme,
            tau_themes::names::USER_PROMPT_QUEUED,
            value,
            osc8_links,
        )
        .content
    };
    let styled_marker = |value| {
        markdown_block_with_osc8(
            theme,
            tau_themes::names::QUEUED_INDICATOR,
            value,
            osc8_links,
        )
        .content
    };
    let (first, last, unabridged) = if text.len() <= QUEUED_PROJECTION_WINDOW_BYTES {
        let mut prompt = styled_prompt(text);
        let first = queued_styled_line(&prompt, false);
        let last = queued_styled_line(&prompt, true);
        for span in queued_marker(theme, osc8_links).spans() {
            prompt.push(span.clone());
        }
        (first, last, Some(prompt))
    } else {
        let literal = |value: &str| {
            tau_cli_term::resolve::themed_block(theme, tau_themes::names::USER_PROMPT_QUEUED, value)
                .content
        };
        let first = bounded_queued_line_start(text);
        let first = if text[first.len()..].starts_with(['\r', '\n']) {
            styled_prompt(first)
        } else {
            literal(first)
        };
        (first, literal(bounded_queued_line_end(text)), None)
    };
    tau_cli_term::TwoLineElision {
        prefix,
        first,
        last,
        first_omissions: vec![styled_prompt("   ┄"), styled_prompt("┄")],
        last_omissions: vec![styled_prompt("┄ "), styled_prompt("┄")],
        labels: vec![
            queued_marker(theme, osc8_links),
            styled_marker(" (q)"),
            styled_marker("q"),
        ],
        unabridged,
    }
}

/// Takes a single logical line without reparsing spans outside their Markdown
/// context, or letting a multi-line table expand inside the elision.
fn queued_styled_line(text: &tau_cli_term::StyledText, last: bool) -> tau_cli_term::StyledText {
    let mut line = Vec::new();
    for span in text.spans().iter().flat_map(|span| {
        span.table.as_ref().map_or_else(
            || std::slice::from_ref(span),
            |table| table.fallback.spans(),
        )
    }) {
        let mut span = span.clone();
        if last {
            if let Some(newline) = span.text.rfind(['\r', '\n']) {
                line.clear();
                span.text.drain(..=newline);
            }
        } else if let Some(newline) = span.text.find(['\r', '\n']) {
            span.text.truncate(newline);
            if !span.text.is_empty() {
                line.push(span);
            }
            break;
        }
        if !span.text.is_empty() {
            line.push(span);
        }
    }
    line.into()
}

/// Parses the timer id and occurrence count from a wakeup context id.
pub(super) fn timer_wakeup_ctx(ctx_id: Option<&str>) -> Option<(&str, &str)> {
    let rest = ctx_id?.strip_prefix(TIMER_WAKEUP_CTX_PREFIX)?;
    rest.rsplit_once(':')
}

/// Builds user-visible timer wakeup summary text.
pub(super) fn timer_wakeup_summary(timer_id: &str, text: Option<&str>) -> String {
    let Some(text) = text else {
        return format!("Timer `{timer_id}` woke this agent");
    };
    let trimmed = text.trim();
    let timer_prefix = format!("Timer `{timer_id}` fired:");
    // Current timer producers submit an informational notice; older events
    // contain the body directly. Only remove this one known outer frame when
    // its body matches the correlated timer. Payload tags and entity spellings
    // are not markup for the UI to parse or decode.
    let trimmed = trimmed
        .strip_prefix("<notice role=\"information\">")
        .and_then(|body| body.strip_suffix("</notice>"))
        .map(|body| {
            body.strip_prefix('\n')
                .and_then(|b| b.strip_suffix('\n'))
                .unwrap_or(body)
        })
        .filter(|body| body.starts_with(&timer_prefix))
        .unwrap_or(trimmed);
    timer_summary_from_body(timer_id, trimmed)
}

/// Summarize original producer bytes without interpreting literal payload
/// markup.
pub(super) fn timer_body_summary(
    timer_id: &str,
    body: tau_proto::InternalPromptBody<'_>,
) -> String {
    timer_summary_from_body(timer_id, body.as_str())
}

/// Apply only timer prose shortening, shared with the historical fallback.
fn timer_summary_from_body(timer_id: &str, body: &str) -> String {
    let timer_prefix = format!("Timer `{timer_id}` fired:");
    let message = body
        .strip_prefix(&timer_prefix)
        .map(str::trim)
        .unwrap_or(body);
    if message.is_empty() {
        format!("Timer `{timer_id}` woke this agent")
    } else {
        format!("Timer `{timer_id}` woke this agent:\n{message}")
    }
}

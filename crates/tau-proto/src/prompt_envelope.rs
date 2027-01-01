#[cfg(test)]
mod tests;
use std::borrow::Cow;
use std::fmt;

/// Harness-selected presentation for authenticated injected text.
///
/// Absence on stored spans retains the historical internal projection. This
/// discriminator controls presentation only, never activation or authority.
/// Family selection, escaping, and carrier rules follow
/// `SPEC-context-output-formatting#registered-injected-context-envelopes`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticEnvelope {
    /// Observed agent activity, not a direct request from that agent.
    AgentUpdate,
    /// Same-session agent-authored message.
    AgentMessage,
    /// Cross-session agent-authored message.
    PeerMessage,
    /// Local CLI message with its existing reply capability.
    CliMessage,
    /// Harness-authenticated delegate bootstrap.
    AgentContext,
    /// Tool completion scheduling notification, separate from output.
    ToolCompletion,
    /// Result of a requested compaction.
    CompactionResult,
    /// Context budget advisory.
    ContextSizeAlert,
    /// Loop-guard instruction.
    LoopGuard,
    /// Request to update work status.
    StatusReminder,
    /// Session restore or change notice.
    SessionNotice,
    /// Current tool availability.
    ToolAvailability,
    /// Output-length continuation instruction.
    OutputContinuation,
    /// Availability of archived context.
    CompactionRecall,
    /// Provisional local-summary request.
    SummaryRequest,
    /// Provisional local-summary continuation.
    SummaryContinuation,
    /// Explicitly loaded skill body, classified from its loader provenance.
    Skill,
    /// Content from an authenticated configured extension.
    ExtensionOutput,
}

impl SemanticEnvelope {
    /// Render this authenticated family at its original admission time.
    #[must_use]
    pub fn render_at(self, time: crate::UnixMicros, body: &str) -> String {
        self.family().with_time(self.render(body), time)
    }

    /// Render authenticated metadata at its original admission time.
    #[must_use]
    pub fn render_fields_at(
        self,
        time: crate::UnixMicros,
        headers: &[(&str, String)],
        body: &str,
    ) -> String {
        self.family()
            .with_time(self.render_fields(headers, body), time)
    }

    /// Select the registered family from typed harness provenance, not text.
    #[must_use]
    pub const fn family(self) -> RegisteredPayloadEnvelope {
        match self {
            Self::Skill => SKILLS_PAYLOAD_ENVELOPE,
            Self::ExtensionOutput => EXTENSION_OUTPUT_PAYLOAD_ENVELOPE,
            _ => SEMANTIC_PAYLOAD_ENVELOPES[self as usize],
        }
    }

    /// Escape the complete body and frame it in exactly one semantic family.
    #[must_use]
    pub fn render(self, body: &str) -> String {
        self.family().render(body)
    }

    /// Render notice metadata as registered attributes, not tool-output
    /// headers. Attribute values and exact closing delimiters are escaped
    /// independently.
    #[must_use]
    pub fn render_fields(self, headers: &[(&str, String)], body: &str) -> String {
        let attributes = headers
            .iter()
            .map(|(name, value)| (*name, crate::visible_escape_metadata(value)))
            .collect::<Vec<_>>();
        self.family()
            .render_attributed(&attributes, body)
            .expect("semantic metadata follows the shared registry")
    }
}

/// Closed semantic families for harness-owned injected-user projections.
pub const SEMANTIC_PAYLOAD_ENVELOPES: [RegisteredPayloadEnvelope; 16] = [
    RegisteredPayloadEnvelope {
        name: "agent_update",
        opening: PayloadEnvelopeOpening::Attributed("<agent_update "),
        ordered_attributes: &[
            "agent",
            "event",
            "status",
            "task",
            "category",
            "attempt",
            "next_retry_delay_secs",
            "threshold_minutes",
            "reason",
        ],
        exact_close: "</agent_update>",
        visible_close: "&lt;/agent_update&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    },
    RegisteredPayloadEnvelope {
        name: "agent_message",
        opening: PayloadEnvelopeOpening::Attributed("<agent_message "),
        ordered_attributes: &["sender"],
        exact_close: "</agent_message>",
        visible_close: "&lt;/agent_message&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    },
    RegisteredPayloadEnvelope {
        name: "peer_message",
        opening: PayloadEnvelopeOpening::Attributed("<peer_message "),
        ordered_attributes: &[
            "sender_session",
            "sender_agent",
            "intended_recipient",
            "current",
        ],
        exact_close: "</peer_message>",
        visible_close: "&lt;/peer_message&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    },
    RegisteredPayloadEnvelope {
        name: "cli_message",
        opening: PayloadEnvelopeOpening::Attributed("<cli_message "),
        ordered_attributes: &["reply_mode", "recipient"],
        exact_close: "</cli_message>",
        visible_close: "&lt;/cli_message&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    },
    semantic_family(
        "agent_context",
        "<agent_context>",
        "</agent_context>",
        "&lt;/agent_context&gt;",
    ),
    semantic_family(
        "tool_completion",
        "<tool_completion>",
        "</tool_completion>",
        "&lt;/tool_completion&gt;",
    ),
    semantic_family(
        "compaction_result",
        "<compaction_result>",
        "</compaction_result>",
        "&lt;/compaction_result&gt;",
    ),
    semantic_family(
        "context_size_alert",
        "<context_size_alert>",
        "</context_size_alert>",
        "&lt;/context_size_alert&gt;",
    ),
    semantic_family(
        "loop_guard",
        "<loop_guard>",
        "</loop_guard>",
        "&lt;/loop_guard&gt;",
    ),
    semantic_family(
        "status_reminder",
        "<status_reminder>",
        "</status_reminder>",
        "&lt;/status_reminder&gt;",
    ),
    semantic_family(
        "session_notice",
        "<session_notice>",
        "</session_notice>",
        "&lt;/session_notice&gt;",
    ),
    semantic_family(
        "tool_availability",
        "<tool_availability>",
        "</tool_availability>",
        "&lt;/tool_availability&gt;",
    ),
    semantic_family(
        "output_continuation",
        "<output_continuation>",
        "</output_continuation>",
        "&lt;/output_continuation&gt;",
    ),
    semantic_family(
        "pre_compaction_transcript",
        "<pre_compaction_transcript>",
        "</pre_compaction_transcript>",
        "&lt;/pre_compaction_transcript&gt;",
    ),
    semantic_family(
        "summary_request",
        "<summary_request>",
        "</summary_request>",
        "&lt;/summary_request&gt;",
    ),
    semantic_family(
        "summary_continuation",
        "<summary_continuation>",
        "</summary_continuation>",
        "&lt;/summary_continuation&gt;",
    ),
];

/// Model-facing frame for typed fallback summaries, not an internal
/// instruction.
pub const COMPACTION_RECAP_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = semantic_family(
    "compaction_recap",
    "<compaction_recap>",
    "</compaction_recap>",
    "&lt;/compaction_recap&gt;",
);

/// Construct registry metadata without duplicating the carrier contract.
const fn semantic_family(
    name: &'static str,
    open: &'static str,
    close: &'static str,
    visible_close: &'static str,
) -> RegisteredPayloadEnvelope {
    RegisteredPayloadEnvelope {
        name,
        opening: PayloadEnvelopeOpening::Fixed(open),
        ordered_attributes: &[],
        exact_close: close,
        visible_close,
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    }
}

/// The model-context carrier in which a registered payload envelope appears.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadEnvelopeCarrier {
    /// A complete free-form text part in a user-role message.
    GenericUserText,
    /// Canonical message-fact text projected in user or assistant role
    /// according to the typed event direction.
    GenericUserOrAssistantText,
    /// A protocol-typed tool result whose body carries its own external-data
    /// frame.
    TypedToolResult,
}

/// Opening-sentinel shape for one registered payload-envelope family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadEnvelopeOpening {
    /// The complete opening sentinel has no attributes.
    Fixed(&'static str),
    /// The opening sentinel starts with the tag name followed by registered
    /// attributes.
    Attributed(&'static str),
}

/// Shared metadata for one top-level XML-lite payload-envelope family.
///
/// `SPEC-context-output-formatting` owns this registry contract,
/// including the distinction between carrier provenance and payload-local
/// markup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegisteredPayloadEnvelope {
    /// Stable XML-lite tag name.
    pub name: &'static str,
    /// Fixed or attributed opening-sentinel shape.
    pub opening: PayloadEnvelopeOpening,
    /// Dynamic attribute names in deterministic rendering order.
    pub ordered_attributes: &'static [&'static str],
    /// Exact trusted closing sentinel appended by the owning renderer.
    pub exact_close: &'static str,
    /// Visible replacement for exact closing-sentinel collisions in payload
    /// text.
    pub visible_close: &'static str,
    /// Model-context carrier in which the outer family is used.
    pub carrier: PayloadEnvelopeCarrier,
}

/// A registered tag, its serialized arguments, and its optional escaped body.
pub(crate) struct ContextEnvelope<'a> {
    /// Owns both tag names and the payload's exact-close escaping convention.
    pub(crate) tag: RegisteredPayloadEnvelope,
    /// Validated, ordered attributes, including their leading spaces.
    pub(crate) args: &'a str,
    /// `None` is metadata only; `Some("")` is a present empty body.
    pub(crate) payload: Option<&'a str>,
}

impl fmt::Display for ContextEnvelope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{}{}", self.tag.name, self.args)?;
        let Some(body) = self.payload else {
            return f.write_str("/>");
        };
        f.write_str(">\n")?;
        f.write_str(body)?;
        if !body.ends_with('\n') {
            f.write_str("\n")?;
        }
        f.write_str(self.tag.exact_close)
    }
}

impl RegisteredPayloadEnvelope {
    /// Add a known admission time to bytes produced by this registered
    /// serializer.
    ///
    /// This is not a payload classifier: callers must already own the typed
    /// family and its serialized outer frame. Unknown historical time is
    /// omitted.
    #[must_use]
    pub fn with_time(self, rendered: String, time: crate::UnixMicros) -> String {
        self.with_formatted_time(rendered, format_envelope_time(time))
    }

    /// Preserve the exact established local-summary continuation wire format.
    pub(crate) fn with_legacy_summary_steer_time(
        self,
        rendered: String,
        time: crate::UnixMicros,
    ) -> String {
        let seconds = time.get() / 1_000_000;
        let stamp = (time.get() != 0).then(|| {
            format!(
                "{:02}:{:02}:{:02}Z",
                seconds / 3_600 % 24,
                seconds / 60 % 60,
                seconds % 60
            )
        });
        self.with_formatted_time(rendered, stamp)
    }

    fn with_formatted_time(self, rendered: String, time: Option<String>) -> String {
        let Some(time) = time else {
            return rendered;
        };
        let prefix = format!("<{}", self.name);
        assert!(
            rendered.starts_with(&prefix),
            "registered serializer opening"
        );
        let mut output = String::with_capacity(rendered.len() + time.len() + 8);
        output.push_str(&prefix);
        output.push_str(" time=\"");
        output.push_str(&time);
        output.push('"');
        output.push_str(&rendered[prefix.len()..]);
        output
    }

    /// Frame a body using this family's registered delimiters and exact-close
    /// escaping, without attributes.
    #[must_use]
    pub fn render(self, body: &str) -> String {
        match self.opening {
            PayloadEnvelopeOpening::Fixed(_) => ContextEnvelope {
                tag: self,
                args: "",
                payload: Some(&self.escape_body(body)),
            }
            .to_string(),
            PayloadEnvelopeOpening::Attributed(_) => self
                .render_attributed(&[], body)
                .expect("empty attributes follow the shared registry"),
        }
    }

    /// Neutralize this family's exact close while preserving every other byte.
    #[must_use]
    pub fn escape_body<'a>(self, body: &'a str) -> Cow<'a, str> {
        escape_exact_sentinel_close(body, self.exact_close, self.visible_close)
    }

    /// Remove only this family's leading timestamp for presentation inspection.
    /// Recognizes both the current and historical lexical shapes without
    /// interpreting provenance or traversing payload text.
    #[must_use]
    pub fn without_time(self, text: &str) -> Cow<'_, str> {
        let prefix = format!("<{} time=\"", self.name);
        if let Some(rest) = text.strip_prefix(&prefix)
            && let Some(end) = rest.as_bytes().iter().take(21).position(|&b| b == b'"')
            && matches_envelope_time_shape(&rest[..end])
        {
            Cow::Owned(format!("<{}{}", self.name, &rest[end + 1..]))
        } else {
            Cow::Borrowed(text)
        }
    }

    /// Return whether text is exactly one lexically closed instance of this
    /// family. Presentation matching does not establish source authority.
    #[must_use]
    pub fn matches_whole(self, text: &str) -> bool {
        let untimed = self.without_time(text);
        let text = untimed.as_ref();
        if self == SKILLS_PAYLOAD_ENVELOPE && text == "<skills/>" {
            return true;
        }
        if let PayloadEnvelopeOpening::Attributed(prefix) = self.opening
            && let Some(attributes) = text
                .strip_prefix(prefix)
                .and_then(|text| text.strip_suffix("/>"))
        {
            return !attributes.contains('>');
        }
        let body = match self.opening {
            PayloadEnvelopeOpening::Fixed(open) => text.strip_prefix(open),
            PayloadEnvelopeOpening::Attributed(_)
                if self == SKILLS_PAYLOAD_ENVELOPE && text.starts_with("<skills>") =>
            {
                text.strip_prefix("<skills>")
            }
            PayloadEnvelopeOpening::Attributed(prefix) => text
                .strip_prefix(prefix)
                .and_then(|rest| rest.split_once('>').map(|(_, body)| body)),
        };
        body.and_then(|body| body.strip_suffix(self.exact_close))
            .is_some_and(|body| !body.contains(self.exact_close))
    }

    /// Render one attributed envelope while enforcing the registry's attribute
    /// order.
    pub fn render_attributed(
        self,
        attributes: &[(&str, String)],
        body: &str,
    ) -> Result<String, PayloadEnvelopeRenderError> {
        self.render_attributed_with_custom(attributes, &crate::ContextAttributes::default(), body)
    }

    /// Render registered source metadata and validated producer-defined
    /// attributes.
    ///
    /// Custom names remain ordinary unprefixed names. They cannot override a
    /// registered field, even when that field is absent from this occurrence.
    pub fn render_attributed_with_custom(
        self,
        attributes: &[(&str, String)],
        custom: &crate::ContextAttributes,
        body: &str,
    ) -> Result<String, PayloadEnvelopeRenderError> {
        self.render_optional_payload(attributes, custom, (!body.is_empty()).then_some(body))
    }

    /// Render a producer that distinguishes an absent body from a present
    /// empty body, such as an empty discovery document.
    pub(crate) fn render_optional_payload(
        self,
        attributes: &[(&str, String)],
        custom: &crate::ContextAttributes,
        body: Option<&str>,
    ) -> Result<String, PayloadEnvelopeRenderError> {
        let PayloadEnvelopeOpening::Attributed(_) = self.opening else {
            return Err(PayloadEnvelopeRenderError::FixedOpening);
        };
        let mut next_index = 0;
        for (name, _) in attributes {
            let Some(relative) = self.ordered_attributes[next_index..]
                .iter()
                .position(|expected| expected == name)
            else {
                return Err(PayloadEnvelopeRenderError::UnknownOrMisorderedAttribute(
                    (*name).to_owned(),
                ));
            };
            next_index += relative + 1;
        }
        for (name, _) in custom.iter() {
            if self.ordered_attributes.contains(&name) {
                return Err(PayloadEnvelopeRenderError::UnknownOrMisorderedAttribute(
                    name.to_owned(),
                ));
            }
        }

        let escaped_body = body.map(|text| self.escape_body(text));
        let mut output = String::new();
        // Historical attributed openers keep the space even with no fields;
        // the discovery list is spelled `<skills>` without attributes.
        if attributes.is_empty()
            && custom.iter().next().is_none()
            && self != SKILLS_PAYLOAD_ENVELOPE
        {
            output.push(' ');
        }
        let attributes = attributes
            .iter()
            .map(|(name, value)| (*name, value.as_str()));
        for (name, value) in attributes.chain(custom.iter()) {
            output.push(' ');
            output.push_str(name);
            output.push_str("=\"");
            output.push_str(&escape_payload_envelope_attribute(
                &crate::visible_escape_metadata(value),
            ));
            output.push('"');
        }
        Ok(ContextEnvelope {
            tag: self,
            args: &output,
            payload: escaped_body.as_deref(),
        }
        .to_string())
    }
}

fn matches_envelope_time_shape(time: &str) -> bool {
    let shape: &[u8] = match time.len() {
        20 => b"####-##-##T##:##:##Z",
        9 => b"##:##:##Z",
        _ => return false,
    };
    time.bytes().zip(shape).all(|(byte, &expected)| {
        if expected == b'#' {
            byte.is_ascii_digit()
        } else {
            byte == expected
        }
    })
}

/// Format a known UTC admission time as whole-second RFC 3339.
///
/// Omit unknown historical time (zero) and unrepresentable dates.
#[must_use]
pub fn format_envelope_time(time: crate::UnixMicros) -> Option<String> {
    if time.get() == 0 {
        return None;
    }
    let timestamp = jiff::Timestamp::from_microsecond(i64::try_from(time.get()).ok()?).ok()?;
    Some(format!("{timestamp:.0}"))
}

/// Protect internal close tokens in untrusted provider-facing material.
pub fn escape_internal_closes(body: &str) -> Cow<'_, str> {
    let mut escaped = crate::TAU_INTERNAL_PAYLOAD_ENVELOPE.escape_body(body);
    for family in crate::SEMANTIC_PAYLOAD_ENVELOPES {
        if escaped.contains(family.exact_close) {
            escaped = Cow::Owned(escaped.replace(family.exact_close, family.visible_close));
        }
    }
    escaped
}

/// Project untrusted generic context text before applying source-specific
/// framing. Output budgeting and prompt assembly must account for the same
/// visible escapes.
pub fn project_untrusted_context_text(body: &str) -> Cow<'_, str> {
    match TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE.escape_body(body) {
        Cow::Borrowed(body) => escape_internal_closes(body),
        Cow::Owned(body) => Cow::Owned(escape_internal_closes(&body).into_owned()),
    }
}

/// Why a registered attributed envelope could not be rendered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PayloadEnvelopeRenderError {
    /// The selected family has a fixed opening and accepts no attributes.
    FixedOpening,
    /// An attribute is unknown, duplicated, or appears out of registry order.
    UnknownOrMisorderedAttribute(String),
}

impl fmt::Display for PayloadEnvelopeRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FixedOpening => formatter.write_str("payload envelope has a fixed opening"),
            Self::UnknownOrMisorderedAttribute(name) => {
                write!(
                    formatter,
                    "unknown or misordered payload attribute `{name}`"
                )
            }
        }
    }
}

/// Registered output from an exact tool invocation, including nonterminal
/// batches.
pub const TAU_TOOL_OUTPUT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "tool_output",
    opening: PayloadEnvelopeOpening::Attributed("<tool_output "),
    ordered_attributes: &["call_id", "terminal", "omitted_bytes"],
    exact_close: "</tool_output>",
    visible_close: "&lt;/tool_output&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Registered attributed envelope for direct Tau user-channel input.
pub const USER_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "user",
    opening: PayloadEnvelopeOpening::Attributed("<user "),
    ordered_attributes: &["source", "delayed"],
    exact_close: "</user>",
    visible_close: "&lt;/user&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Registered attributed output from a configured extension, not direct user
/// input.
pub const TAU_EXTENSION_OUTPUT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope =
    RegisteredPayloadEnvelope {
        name: "tau_extension_output",
        opening: PayloadEnvelopeOpening::Attributed("<tau_extension_output "),
        ordered_attributes: &["publisher", "operation_id"],
        exact_close: "</tau_extension_output>",
        visible_close: "&lt;/tau_extension_output&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    };

/// New configured-extension deliveries use an unprefixed family. The legacy
/// family remains recognizable for committed text, never selected by new
/// intake.
pub const EXTENSION_OUTPUT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope =
    RegisteredPayloadEnvelope {
        name: "extension_output",
        opening: PayloadEnvelopeOpening::Attributed("<extension_output "),
        ordered_attributes: &["publisher"],
        exact_close: "</extension_output>",
        visible_close: "&lt;/extension_output&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    };

/// Output of a user-run command included in agent context.
pub const USER_COMMAND_OUTPUT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope =
    RegisteredPayloadEnvelope {
        name: "user_command_output",
        opening: PayloadEnvelopeOpening::Attributed("<user_command_output "),
        ordered_attributes: &["publisher"],
        exact_close: "</user_command_output>",
        visible_close: "&lt;/user_command_output&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    };

/// A configured extension's report that an earlier directory update lock is
/// gone.
pub const DIRECTORY_LOCK_LOST_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope =
    RegisteredPayloadEnvelope {
        name: "directory_lock_lost",
        opening: PayloadEnvelopeOpening::Attributed("<directory_lock_lost "),
        ordered_attributes: &["publisher"],
        exact_close: "</directory_lock_lost>",
        visible_close: "&lt;/directory_lock_lost&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    };

/// Prompt submitted when a configured extension's timer elapses.
pub const TIMER_FIRED_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "timer_fired",
    opening: PayloadEnvelopeOpening::Attributed("<timer_fired "),
    ordered_attributes: &["publisher"],
    exact_close: "</timer_fired>",
    visible_close: "&lt;/timer_fired&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Registered fieldless envelope for harness-authenticated asynchronous input.
pub const TAU_INTERNAL_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "tau_internal",
    opening: PayloadEnvelopeOpening::Fixed("<tau_internal>"),
    ordered_attributes: &[],
    exact_close: "</tau_internal>",
    visible_close: "&lt;/tau_internal&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Registered local advisory guidance, separate from external message bodies.
pub const NOTICE_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "notice",
    opening: PayloadEnvelopeOpening::Attributed("<notice "),
    ordered_attributes: &["publisher", "origin", "authority", "role"],
    exact_close: "</notice>",
    visible_close: "&lt;/notice&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Registered attributed envelope for canonical external message facts.
pub const MESSAGE_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "message",
    opening: PayloadEnvelopeOpening::Attributed("<message "),
    ordered_attributes: &[
        "event",
        "publisher",
        "message_ref_publisher",
        "message_ref",
        "root_id",
        "previous_id",
        "reply_to_id",
        "sender_ref",
        "sender_display",
        "sender_auth",
        "sender_trust",
        "recipient_ref",
        "recipient_display",
        "conversation",
        "source",
        "route.current",
        "target",
        "reaction",
        "mentions",
        "reply_relation",
        "reply_to_publisher",
        "reply_to",
        "content_trust",
    ],
    exact_close: "</message>",
    visible_close: "&lt;/message&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserOrAssistantText,
};

/// Registered parent quote attached to the preceding canonical message text
/// part.
pub const QUOTED_MESSAGE_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "quoted_message",
    opening: PayloadEnvelopeOpening::Attributed("<quoted_message "),
    ordered_attributes: &[
        "message_ref_publisher",
        "message_ref",
        "author",
        "excerpt",
        "content_trust",
    ],
    exact_close: "</quoted_message>",
    visible_close: "&lt;/quoted_message&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Historical typed web-result envelope retained for recognition and scanning.
/// New web results use `ToolResponse`, not this envelope.
pub const TAU_WEB_CONTENT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "tau_web_content",
    opening: PayloadEnvelopeOpening::Attributed("<tau_web_content "),
    ordered_attributes: &["adapter", "operation", "content_trust"],
    exact_close: "</tau_web_content>",
    visible_close: "&lt;/tau_web_content&gt;",
    carrier: PayloadEnvelopeCarrier::TypedToolResult,
};

/// Registered attributed envelope for a committed background-tool preview.
pub const TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope =
    RegisteredPayloadEnvelope {
        name: "tau_background_result",
        opening: PayloadEnvelopeOpening::Attributed("<tau_background_result "),
        ordered_attributes: &[
            "call_id",
            "tool",
            "tool_outcome",
            "delivery",
            "rendered_bytes",
            "retrieval",
            "process_outcome",
            "process_source",
            "process_success",
            "termination_reason",
            "exit_code",
            "signal",
            "timed_out",
            "message_bytes",
            "message_truncated",
        ],
        exact_close: "</tau_background_result>",
        visible_close: "&lt;/tau_background_result&gt;",
        carrier: PayloadEnvelopeCarrier::GenericUserText,
    };

/// Registered envelope for lazy discovery guidance and current applicability.
pub const TAU_DISCOVERY_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "tau_discovery",
    opening: PayloadEnvelopeOpening::Fixed("<tau_discovery>"),
    ordered_attributes: &[],
    exact_close: "</tau_discovery>",
    visible_close: "&lt;/tau_discovery&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Current discovery guidance; stored legacy discovery text remains unchanged.
pub const DISCOVERY_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = semantic_family(
    "discovery",
    "<discovery>",
    "</discovery>",
    "&lt;/discovery&gt;",
);

/// Catalog advertisements grouped into one discovery envelope.
pub const SKILLS_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    opening: PayloadEnvelopeOpening::Attributed("<skills "),
    ordered_attributes: &["updated"],
    ..semantic_family("skills", "<skills>", "</skills>", "&lt;/skills&gt;")
};

/// Current remembered cwd of a visible shell tool, not a command or file scan.
pub const WORKDIR_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "workdir",
    opening: PayloadEnvelopeOpening::Attributed("<workdir "),
    ordered_attributes: &["tool", "status"],
    exact_close: "</workdir>",
    visible_close: "&lt;/workdir&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// One discovered instruction file, optionally replacing earlier instructions.
pub const AGENTS_MD_PAYLOAD_ENVELOPE: RegisteredPayloadEnvelope = RegisteredPayloadEnvelope {
    name: "agents_md",
    opening: PayloadEnvelopeOpening::Attributed("<agents_md "),
    ordered_attributes: &["path", "applies_to", "updated", "format"],
    exact_close: "</agents_md>",
    visible_close: "&lt;/agents_md&gt;",
    carrier: PayloadEnvelopeCarrier::GenericUserText,
};

/// Return every registered top-level model-facing payload-envelope family.
#[must_use]
pub const fn registered_payload_envelopes() -> &'static [RegisteredPayloadEnvelope] {
    &[
        EXTENSION_OUTPUT_PAYLOAD_ENVELOPE,
        USER_COMMAND_OUTPUT_PAYLOAD_ENVELOPE,
        DIRECTORY_LOCK_LOST_PAYLOAD_ENVELOPE,
        TIMER_FIRED_PAYLOAD_ENVELOPE,
        DISCOVERY_PAYLOAD_ENVELOPE,
        SKILLS_PAYLOAD_ENVELOPE,
        WORKDIR_PAYLOAD_ENVELOPE,
        AGENTS_MD_PAYLOAD_ENVELOPE,
        SEMANTIC_PAYLOAD_ENVELOPES[0],
        SEMANTIC_PAYLOAD_ENVELOPES[1],
        SEMANTIC_PAYLOAD_ENVELOPES[2],
        SEMANTIC_PAYLOAD_ENVELOPES[3],
        SEMANTIC_PAYLOAD_ENVELOPES[4],
        SEMANTIC_PAYLOAD_ENVELOPES[5],
        SEMANTIC_PAYLOAD_ENVELOPES[6],
        SEMANTIC_PAYLOAD_ENVELOPES[7],
        SEMANTIC_PAYLOAD_ENVELOPES[8],
        SEMANTIC_PAYLOAD_ENVELOPES[9],
        SEMANTIC_PAYLOAD_ENVELOPES[10],
        SEMANTIC_PAYLOAD_ENVELOPES[11],
        SEMANTIC_PAYLOAD_ENVELOPES[12],
        SEMANTIC_PAYLOAD_ENVELOPES[13],
        SEMANTIC_PAYLOAD_ENVELOPES[14],
        SEMANTIC_PAYLOAD_ENVELOPES[15],
        COMPACTION_RECAP_PAYLOAD_ENVELOPE,
        USER_PAYLOAD_ENVELOPE,
        TAU_EXTENSION_OUTPUT_PAYLOAD_ENVELOPE,
        TAU_INTERNAL_PAYLOAD_ENVELOPE,
        MESSAGE_PAYLOAD_ENVELOPE,
        NOTICE_PAYLOAD_ENVELOPE,
        QUOTED_MESSAGE_PAYLOAD_ENVELOPE,
        TAU_WEB_CONTENT_PAYLOAD_ENVELOPE,
        TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE,
        TAU_TOOL_OUTPUT_PAYLOAD_ENVELOPE,
        TAU_DISCOVERY_PAYLOAD_ENVELOPE,
    ]
}

/// Return registered families used by the shared generic user-role text
/// carrier.
pub fn generic_user_payload_envelopes() -> impl Iterator<Item = &'static RegisteredPayloadEnvelope>
{
    registered_payload_envelopes().iter().filter(|family| {
        matches!(
            family.carrier,
            PayloadEnvelopeCarrier::GenericUserText
                | PayloadEnvelopeCarrier::GenericUserOrAssistantText
        )
    })
}

/// Replace only one envelope family's exact closing sentinel in an assembled
/// body.
///
/// Callers supply hard-coded `exact_close` and `visible_close` constants, apply
/// domain normalization and bounds before this function, and append the trusted
/// exact close afterward. The returned body preserves every nonmatching byte.
#[must_use]
pub fn escape_exact_sentinel_close<'a>(
    body: &'a str,
    exact_close: &str,
    visible_close: &str,
) -> Cow<'a, str> {
    if body.contains(exact_close) {
        Cow::Owned(body.replace(exact_close, visible_close))
    } else {
        Cow::Borrowed(body)
    }
}

/// Escape one validated dynamic XML-lite attribute value.
#[must_use]
pub fn escape_payload_envelope_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}
